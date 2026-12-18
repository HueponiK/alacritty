use std::ops::DerefMut;
use std::sync::LazyLock;
use std::time::Instant;

use memchr::{memchr, memchr3, memmem};
use vte::ansi;

use super::{Command, Pixels, Result, command, decode};
use crate::event::EventListener;
use crate::grid::Dimensions;
use crate::term::Term;

// Kitty permits 4096 bytes of encoded payload. Bound the control string separately from
// the multi-chunk upload, including when an application never sends a terminator.
const MAX_APC: usize = 4096 + 1024;
static APC: LazyLock<memmem::Finder<'static>> = LazyLock::new(|| memmem::Finder::new(b"\x1b_"));

#[derive(Default)]
enum State {
    #[default]
    Text,
    Apc,
    Graphics,
    Terminator,
}

/// PTY processor for Alacritty, including Kitty APCs which vte otherwise discards.
/// VTE still consumes the APC introducer and terminator, so interrupted escape sequences
/// and synchronized updates share the same parser state as regular text.
#[derive(Default)]
pub struct Processor {
    ansi: ansi::Processor,
    state: State,
    escape: bool,
    buffer: Vec<u8>,
}

impl Processor {
    pub fn advance<T: EventListener>(&mut self, mut term: &mut Term<T>, bytes: &[u8]) {
        self.advance_with(&mut term, bytes, |term, cmd, data| {
            decode::decode(cmd, data, term.graphics_limit())
        });
    }

    pub fn sync_timeout(&self) -> Option<Instant> {
        self.ansi.sync_timeout().sync_timeout()
    }

    pub fn stop_sync<T: EventListener>(&mut self, term: &mut Term<T>) {
        self.ansi.stop_sync(term);
    }

    /// Return whether this batch requires a wakeup. An upload by itself does not redraw
    /// the terminal until committed. The PTY may release both terminal locks during decode.
    pub(crate) fn advance_with<T, D>(
        &mut self,
        term: &mut D,
        mut bytes: &[u8],
        mut decode_pixels: impl FnMut(&mut D, &Command, Vec<u8>) -> Result<Pixels>,
    ) -> bool
    where
        T: EventListener,
        D: DerefMut<Target = Term<T>>,
    {
        let mut dirty = false;
        while !bytes.is_empty() {
            match self.state {
                State::Text => {
                    // One vectorized scan of ordinary text, without splitting on SGR escapes.
                    let start = if self.escape && bytes[0] == b'_' {
                        Some(0)
                    } else {
                        APC.find(bytes).map(|i| i + 1)
                    };
                    let end = start.map_or(bytes.len(), |i| i + 1);
                    self.escape = bytes[end - 1] == 0x1b;
                    self.ansi.advance(&mut **term, &bytes[..end]);
                    dirty |= self.ansi.sync_bytes_count() < end && (start.is_none() || end > 2);
                    if start.is_some() {
                        self.state = State::Apc;
                    }
                    bytes = &bytes[end..];
                },
                State::Apc => {
                    if bytes[0] == b'G' {
                        bytes = &bytes[1..];
                        self.state = State::Graphics;
                    } else {
                        self.state = State::Text;
                    }
                },
                State::Graphics => {
                    let end = memchr3(0x1b, 0x18, 0x1a, bytes).unwrap_or(bytes.len());
                    let len = end.min((MAX_APC + 1).saturating_sub(self.buffer.len()));
                    self.buffer.extend_from_slice(&bytes[..len]);
                    bytes = &bytes[end..];
                    if let Some(&b) = bytes.first() {
                        if b == 0x1b {
                            bytes = &bytes[1..];
                            self.state = State::Terminator;
                        } else {
                            self.cancel(term);
                        }
                    }
                },
                State::Terminator => {
                    if bytes[0] != b'\\' {
                        self.cancel(term);
                        self.ansi.advance(&mut **term, b"\x1b");
                        self.escape = true;
                        continue;
                    }
                    bytes = &bytes[1..];
                    self.state = State::Text;
                    self.ansi.advance(&mut **term, b"\x1b\\");
                    // Flush preceding buffered cursor/grid changes before acting on the APC,
                    // then resume buffering without issuing an intermediate redraw.
                    let sync = self.sync_timeout().is_some();
                    if sync {
                        self.ansi.stop_sync(&mut **term);
                    }
                    dirty |= Self::dispatch(term, &self.buffer, &mut decode_pixels) && !sync;
                    if sync {
                        self.ansi.advance(&mut **term, b"\x1b[?2026h");
                    }
                    self.buffer.clear();
                },
            }
        }
        dirty
    }

    fn cancel<T>(&mut self, term: &mut Term<T>) {
        self.state = State::Text;
        self.buffer.clear();
        if let Some(graphics) = &mut term.graphics {
            graphics.pending = None;
        }
    }

    fn dispatch<T, D>(
        term: &mut D,
        bytes: &[u8],
        decode_pixels: &mut impl FnMut(&mut D, &Command, Vec<u8>) -> Result<Pixels>,
    ) -> bool
    where
        T: EventListener,
        D: DerefMut<Target = Term<T>>,
    {
        let limit = term.graphics_limit();
        if limit == 0 {
            return false;
        }
        let (header, payload) = match memchr(b';', bytes) {
            Some(i) => (&bytes[..i], &bytes[i + 1..]),
            None => (bytes, &[][..]),
        };
        let graphics = term.graphics.get_or_insert_with(Box::default);
        if bytes.len() > MAX_APC || header.len() > 1024 {
            graphics.pending = None;
            let reply = Command::parse(header)
                .ok()
                .and_then(|cmd| cmd.reply(cmd.get(b'i'), Err("EFBIG:graphics command too large")));
            term.finish_graphics([0, 0], reply, false);
            return false;
        }
        let Ok(cmd) = Command::parse(header) else {
            graphics.pending = None;
            return false;
        };
        let Some((cmd, transfer)) = command::receive(&mut graphics.pending, cmd, payload, limit)
        else {
            return false;
        };
        let decoded =
            transfer.and_then(|data| data.map(|data| decode_pixels(term, &cmd, data)).transpose());
        // The configuration (including whether graphics are enabled) can change during decode.
        let limit = term.graphics_limit();
        if limit == 0 {
            return false;
        }
        let cell = term.cell_size();
        let term = &mut **term;
        let mut graphics = term.graphics.take().unwrap_or_default();
        graphics.flush_scroll();
        let id = graphics.resolve(&cmd);
        let result = id.and_then(|id| graphics.apply(&cmd, id, decoded?, term.grid(), cell, limit));
        if !graphics.images.is_empty() || graphics.pending.is_some() {
            term.graphics = Some(graphics);
        }
        let reply = cmd.reply(id.unwrap_or(cmd.get(b'i')), result.map(|_| ()));
        let dirty = cmd.action() != b'q' && (result.is_ok() || cmd.action() == b'T');
        term.finish_graphics(result.unwrap_or_default(), reply, dirty);
        dirty
    }
}
