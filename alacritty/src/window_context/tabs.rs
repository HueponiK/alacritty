//! Linux tabs share a window, GL context and glyph cache. Only the selected session renders.

use std::iter;
use std::mem;
use std::sync::atomic::Ordering;

use log::error;
use winit::event_loop::EventLoopProxy;

use alacritty_terminal::event::{Event as TerminalEvent, Notify, OnResize};
use alacritty_terminal::event_loop::Notifier;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::tty::foreground_process_path;
use alacritty_terminal::vte::ansi::NamedColor;

use super::{Session, WindowContext};
use crate::cli::WindowOptions;
use crate::display::hint::HintState;
use crate::display::tab_bar::TabBar;
use crate::display::window::ImeInhibitor;
use crate::display::{Display, SizeInfo};
use crate::event::{ActionContext, ClickState, Event, EventProxy, EventType};
use crate::scheduler::{Scheduler, TimerId, Topic};

#[derive(Clone, Copy)]
pub enum TabAction {
    New,
    CloseActive,
    Close(usize),
    Next,
    Previous,
    Last,
    Select(usize),
}

/// The foreground session lives directly in WindowContext, so ordinary input and redraws never
/// search the tab list. Background sessions are ordered as in the bar, omitting the selected tab.
#[derive(Default)]
pub(super) struct Tabs {
    pub background: Vec<Session>,
    active: usize,
    pub pending: Option<TabAction>,
    pub dirty: bool,
    last_size: Option<(usize, usize, [u32; 2])>,
}

impl Tabs {
    pub fn update_bar(&mut self, display: &mut Display) {
        self.dirty = false;
        if self.background.is_empty() {
            display.tab_bar = None;
            return;
        }

        let bar = display.tab_bar.get_or_insert_with(TabBar::new);
        let (before, after) = self.background.split_at(self.active);
        let titles = before
            .iter()
            .map(|s| s.title.as_str())
            .chain(iter::once(display.window.title()))
            .chain(after.iter().map(|s| s.title.as_str()));
        bar.update(titles, self.active);
    }

    /// Resize hidden PTYs only when the common terminal area changes, not on each selection.
    pub fn resize(&mut self, size: SizeInfo) {
        let dimensions = (size.columns(), size.screen_lines(), size.cell_size());
        if self.last_size == Some(dimensions) {
            return;
        }
        self.last_size = Some(dimensions);
        for session in &mut self.background {
            let mut size = size;
            size.reserve_lines(usize::from(session.search_state.history_index.is_some()));
            session.notifier.on_resize(size.into());
            session.terminal.lock().resize(size);
            session.search_state.clear_focused_match();
        }
    }

    /// Answer queries on the originating PTY. Hidden sessions never own the clipboard or cursor.
    pub fn background_event(
        &mut self,
        id: usize,
        payload: EventType,
        ctx: &mut ActionContext<'_, Notifier, EventProxy>,
    ) {
        let EventType::Terminal(event) = payload else { return };
        let Some(index) = self.background.iter().position(|session| session.id == id) else {
            // Already closed, possibly by an earlier event in this very batch.
            return;
        };
        let session = &mut self.background[index];
        match event {
            TerminalEvent::Exit if !session.hold => {
                let index = index + usize::from(index >= self.active);
                self.pending = Some(TabAction::Close(index));
            },
            TerminalEvent::Title(_) | TerminalEvent::ResetTitle
                if !session.preserve_title && ctx.config.window.dynamic_title =>
            {
                let title = match event {
                    TerminalEvent::Title(title) => title,
                    _ => ctx.config.window.identity.title.clone(),
                };
                if session.title != title {
                    session.title = title;
                    self.dirty = true;
                }
            },
            TerminalEvent::PtyWrite(text) => session.notifier.notify(text.into_bytes()),
            TerminalEvent::TextAreaSizeRequest(format) => {
                let terminal = session.terminal.lock();
                let mut size: alacritty_terminal::event::WindowSize = ctx.display.size_info.into();
                size.num_lines = terminal.screen_lines() as u16;
                size.num_cols = terminal.columns() as u16;
                session.notifier.notify(format(size).into_bytes());
            },
            TerminalEvent::ColorRequest(index, format) => {
                let color = match session.terminal.lock().colors()[index] {
                    Some(color) => color,
                    None if index == NamedColor::Cursor as usize => return,
                    None => ctx.display.colors[index].0,
                };
                session.notifier.notify(format(color).into_bytes());
            },
            TerminalEvent::Bell => {
                if !ctx.terminal.is_focused
                    && session.terminal.lock().mode().contains(TermMode::URGENCY_HINTS)
                {
                    ctx.display.window.set_urgent(true);
                }
            },
            _ => (),
        }
    }
}

impl WindowContext {
    pub fn is_active(&self, id: usize) -> bool {
        self.session.id == id
    }

    pub(super) fn tab_action(
        &mut self,
        action: TabAction,
        proxy: &EventLoopProxy<Event>,
        scheduler: &mut Scheduler,
    ) {
        let active = self.tabs.active;
        let last = self.tabs.background.len();
        let action = match action {
            TabAction::Next => TabAction::Select((active + 1) % (last + 1)),
            TabAction::Previous => TabAction::Select(if active == 0 { last } else { active - 1 }),
            TabAction::Last => TabAction::Select(last),
            TabAction::CloseActive => TabAction::Close(active),
            action => action,
        };

        let (index, next, close) = match action {
            TabAction::New => {
                let mut options = WindowOptions::default();
                options.launch = self.launch.clone();
                options.terminal_options.working_directory =
                    foreground_process_path(self.session.master_fd, self.session.shell_pid).ok();
                // Don't disturb the current session if the shell could not be started.
                let session =
                    match Session::new(&self.display, &self.config, options, proxy.clone()) {
                        Ok(session) => session,
                        Err(err) => {
                            error!("Could not open tab: {err}");
                            return;
                        },
                    };
                (last + 1, session, false)
            },
            TabAction::Select(index) if index <= last && index != active => {
                let slot = index - usize::from(index > active);
                (index, self.tabs.background.remove(slot), false)
            },
            TabAction::Close(index) if index <= last => {
                if last == 0 {
                    let _ = proxy.send_event(Event::new(EventType::CloseWindow, self.id()));
                    return;
                }
                if index != active {
                    self.tabs.background.remove(index - usize::from(index > active));
                    self.tabs.active -= usize::from(index < active);
                    self.tab_layout_changed();
                    return;
                }
                let index = active.min(last - 1);
                (index, self.tabs.background.remove(index), true)
            },
            _ => return,
        };

        let mut old = mem::replace(&mut self.session, next);
        old.visible.store(false, Ordering::Relaxed);
        let focused = {
            let mut terminal = old.terminal.lock();
            let focused = mem::take(&mut terminal.is_focused);
            if focused && !close && terminal.mode().contains(TermMode::FOCUS_IN_OUT) {
                old.notifier.notify(&b"\x1b[O"[..]);
            }
            focused
        };
        old.title = self.display.window.set_title(mem::take(&mut self.session.title));
        if !close {
            let slot = active - usize::from(index < active);
            self.tabs.background.insert(slot, old);
        }
        self.tabs.active = index;
        self.session.visible.store(true, Ordering::Relaxed);
        let window_id = self.id();
        for topic in [
            Topic::DelayedSearch,
            Topic::HideScrollbar,
            Topic::PrepareScrollbar,
            Topic::SelectionScrolling,
            Topic::BlinkCursor,
            Topic::BlinkTimeout,
            Topic::ImageAnimation,
        ] {
            scheduler.unschedule(TimerId::new(topic, window_id));
        }
        {
            let mut terminal = self.session.terminal.lock();
            terminal.is_focused = focused;
            if focused && terminal.mode().contains(TermMode::FOCUS_IN_OUT) {
                self.session.notifier.notify(&b"\x1b[I"[..]);
            }
            let inhibit = terminal.mode().contains(TermMode::VI)
                && self.session.search_state.history_index.is_none();
            self.display.window.set_ime_inhibitor(ImeInhibitor::VI, inhibit);
        }
        self.display.ime.set_preedit(None);
        self.display.scrollbar.reset();
        self.display.cursor_hidden = false;
        self.display.highlighted_hint = None;
        self.display.vi_highlighted_hint = None;
        if self.display.hint_state.active() {
            self.display.hint_state = HintState::new(self.config.hints.alphabet());
        }
        self.mouse.click_state = ClickState::None;
        self.mouse.block_hint_launcher = true;
        self.mouse.accumulated_scroll = Default::default();
        self.touch = Default::default();
        self.event_queue
            .push_front(Event::new(TerminalEvent::CursorBlinkingChange.into(), window_id).into());
        self.event_queue
            .push_front(Event::new(TerminalEvent::MouseCursorDirty.into(), window_id).into());
        self.tab_layout_changed();
    }

    fn tab_layout_changed(&mut self) {
        if self.tabs.background.is_empty() {
            self.mouse.over_tab_bar = false;
        }
        self.tabs.update_bar(&mut self.display);
        self.display.pending_update.dirty = true;
        self.display.damage_tracker.frame().mark_fully_damaged();
        self.dirty = true;
    }
}
