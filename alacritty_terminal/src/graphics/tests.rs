use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;

use super::{Processor, Quad};
use crate::event::{Event, EventListener};
use crate::grid::Scroll;
use crate::index::{Column, Line, Point};
use crate::term::{Config, Term};

#[derive(Default)]
struct Replies(RefCell<String>);

impl EventListener for &Replies {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(reply) = event {
            self.0.borrow_mut().push_str(&reply);
        }
    }
}

fn visible(term: &mut Term<&Replies>) -> Vec<Quad> {
    let mut out = Vec::new();
    term.render_images(Instant::now(), |_| [[0; 3]; 256], &mut out);
    out
}

#[test]
fn query_order_quiet_errors_and_unsupported_transports() {
    let replies = Replies::default();
    let mut term = Term::new(Config::default(), &(4, 10), &replies);
    let mut parser = Processor::default();
    parser.advance(
        &mut term,
        b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c\x1b_Ga=p,i=31,q=2\x1b\\",
    );
    assert_eq!(replies.0.take(), "\x1b_Gi=31;OK\x1b\\\x1b[?6c");
    parser.advance(&mut term, b"\x1b_Ga=p,i=31,q=1\x1b\\");
    assert!(replies.0.take().starts_with("\x1b_Gi=31;ENOENT:"));
    for medium in ['f', 't', 's'] {
        parser.advance(&mut term, format!("\x1b_Ga=q,t={medium},i=7;AAAA\x1b\\").as_bytes());
        assert!(replies.0.take().starts_with("\x1b_Gi=7;ENOTSUP:"));
    }
    parser.advance(&mut term, b"\x1b_Ga=q,e=T,i=8,C=1,U=1,t=f\x1b\\");
    assert_eq!(replies.0.take(), "\x1b_Gi=8,e=T,C=1,U=1;OK\x1b\\");
}

#[test]
fn fragmented_upload_commits_at_final_cursor_and_reuses_texture() {
    let replies = Replies::default();
    let mut term = Term::new(Config::default(), &(4, 10), &replies);
    let mut parser = Processor::default();
    for &b in b"a_b\x1b_Ga=T,f=24,i=8,p=9,s=2,v=1,m=1;/wAA\x1b\\" {
        parser.advance(&mut term, &[b]);
    }
    assert!(visible(&mut term).is_empty());
    assert!(replies.0.take().is_empty());
    for &b in b"\x1b[2;3H\x1b_Gm=0;AP8A\x1b\\!" {
        parser.advance(&mut term, &[b]);
    }
    assert_eq!(replies.0.take(), "\x1b_Gi=8,p=9;OK\x1b\\");
    let first = visible(&mut term);
    assert_eq!(first[0].dest, [2., 1., 2., 1.]);
    assert_eq!(first[0].pixels.rgba, [255, 0, 0, 255, 0, 255, 0, 255]);
    assert_eq!(term.grid()[Line(1)][Column(4)].c, '!');
    parser.advance(&mut term, b"\x1b_Ga=p,i=8,p=9,C=1\x1b\\");
    let moved = visible(&mut term);
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].dest[0], 5.);
    assert!(Arc::ptr_eq(&first[0].pixels, &moved[0].pixels));
    assert_eq!(term.grid().cursor.point, Point::new(Line(1), Column(5)));
    parser.advance(&mut term, b"\x1b_Ga=d,d=i,i=8\x1b\\");
    assert!(visible(&mut term).is_empty());
    parser.advance(&mut term, b"\x1b_Ga=p,i=8\x1b\\");
    assert!(Arc::ptr_eq(&first[0].pixels, &visible(&mut term)[0].pixels));
    parser.advance(&mut term, b"\x1b_Ga=d,d=I,i=8\x1b\\\x1b_Ga=p,i=8\x1b\\");
    assert!(visible(&mut term).is_empty());
    assert!(replies.0.take().contains("ENOENT:"));
}

#[test]
fn cancellation_oversize_and_bad_replacement_do_not_corrupt_text_or_image() {
    let replies = Replies::default();
    let mut term = Term::new(Config::default(), &(4, 10), &replies);
    let mut parser = Processor::default();
    parser.advance(&mut term, b"\x1b_Ga=T,f=24,i=1,s=1,v=1,C=1;AAAA\x1b\\");
    let first = visible(&mut term);
    parser.advance(
        &mut term,
        b"\x1b_Ga=T,i=1;!!!!\x1b\\\x1b_Ga=T,i=1;AAAA\x18A\x1b_Ga=T,i=1;\x1b[31mB",
    );
    parser.advance(&mut term, b"\x1b_Ga=T,i=1;");
    parser.advance(&mut term, &[b'A'; 16 * 1024]);
    parser.advance(&mut term, b"\x1b\\C\x1b_other\x1b\\D");
    for (index, expected) in "ABCD".chars().enumerate() {
        assert_eq!(term.grid()[Line(0)][Column(index)].c, expected);
    }
    assert!(Arc::ptr_eq(&first[0].pixels, &visible(&mut term)[0].pixels));
    let reply = replies.0.take();
    assert!(reply.contains("EINVAL:"));
    assert!(reply.contains("EFBIG:"));
}

#[test]
fn synchronized_placement_history_and_alternate_screen_are_isolated() {
    let replies = Replies::default();
    let mut term = Term::new(Config::default(), &(3, 12), &replies);
    let mut parser = Processor::default();
    parser.advance(
        &mut term,
        b"\x1b[?2026h\x1b[1;3H\x1b_Ga=T,s=1,v=1,i=3,C=1;/wAA/w==\x1b\\\x1b[?2026l",
    );
    let original = visible(&mut term);
    assert_eq!(original[0].dest, [2., 0., 1., 1.]);
    parser.advance(&mut term, b"\x1b[?1049h\x1b_Ga=p,i=3\x1b\\");
    assert!(visible(&mut term).is_empty());
    parser.advance(&mut term, b"\x1b_Ga=T,s=1,v=1,i=3,C=1;AP8A/w==\x1b\\");
    assert_eq!(visible(&mut term)[0].pixels.rgba, [0, 255, 0, 255]);
    parser.advance(&mut term, b"\x1b[?1049l\x1b[3;1H\n");
    assert!(visible(&mut term).is_empty());
    term.scroll_display(Scroll::Top);
    assert!(Arc::ptr_eq(&original[0].pixels, &visible(&mut term)[0].pixels));
    parser.advance(&mut term, b"\x1b[3J");
    term.resize((5, 14));
    assert!(visible(&mut term).is_empty());
    parser.advance(&mut term, b"\x1b_Ga=p,i=3,C=1\x1b\\");
    assert_eq!(visible(&mut term)[0].pixels.rgba, [255, 0, 0, 255]);
    parser.advance(&mut term, b"\x1b[2J");
    assert!(visible(&mut term).is_empty());
}

#[test]
fn burst_scrolling_before_new_placement_keeps_distinct_anchors() {
    let replies = Replies::default();
    let mut term = Term::new(Config::default(), &(4, 10), &replies);
    let mut parser = Processor::default();
    parser.advance(&mut term, b"\x1b[4;1H\x1b_Ga=T,i=2,s=1,v=1,C=1;AAAA/w==\x1b\\\n\n");
    parser.advance(&mut term, b"\x1b_Ga=p,i=2,C=1\x1b\\\n");
    let mut rows: Vec<_> = visible(&mut term).iter().map(|q| q.dest[1] as u32).collect();
    rows.sort_unstable();
    assert_eq!(rows, [0, 2]);
}

#[test]
fn virtual_placement_uses_foreground_and_inherited_column() {
    let replies = Replies::default();
    let mut term = Term::new(Config::default(), &(4, 10), &replies);
    let mut parser = Processor::default();
    parser.advance(&mut term, b"\x1b_Ga=T,U=1,C=1,f=24,i=42,s=2,v=1;AAAA////\x1b\\");
    assert!(visible(&mut term).is_empty());
    parser.advance(&mut term, "\x1b[38;2;0;0;42m\u{10eeee}\u{305}\u{10eeee}".as_bytes());
    let images = visible(&mut term);
    assert_eq!(images[0].dest, [0., 0., 2., 1.]);
    parser.advance(&mut term, b"\r \x1b[0m\x1b[K");
    assert!(visible(&mut term).is_empty());
}

#[test]
fn image_numbers_palette_refresh_and_live_disable() {
    let replies = Replies::default();
    let mut term = Term::new(Config::default(), &(4, 10), &replies);
    let mut parser = Processor::default();
    parser.advance(
        &mut term,
        b"\x1b_Gf=8,I=12,s=1,v=1;AQ==\x1b\\\x1b_Gf=8,I=12,s=1,v=1;Ag==\x1b\\\x1b_Ga=p,I=12\x1b\\",
    );
    let first = visible(&mut term);
    assert_eq!(first[0].pixels.rgba, [0, 0, 0, 255]);
    let mut output = Vec::new();
    let mut palette = [[0; 3]; 256];
    palette[2] = [88, 44, 22];
    term.render_images(Instant::now(), |_| palette, &mut output);
    assert_eq!(output[0].pixels.rgba, [88, 44, 22, 255]);
    term.set_options(Config { graphics_limit: 0, ..Config::default() });
    replies.0.take();
    parser.advance(&mut term, b"\x1b_Ga=q,s=1,v=1,i=9;AAAAAA==\x1b\\");
    assert!(visible(&mut term).is_empty());
    assert!(replies.0.take().is_empty());
}

#[test]
fn quota_prefers_unplaced_images_and_delete_aborts_pending_upload() {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let replies = Replies::default();
    let options = Config { graphics_limit: 1, ..Config::default() };
    let mut term = Term::new(options, &(4, 10), &replies);
    let mut parser = Processor::default();
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&vec![0; 512 * 256 * 4]).unwrap();
    let payload = STANDARD.encode(encoder.finish().unwrap());
    for (id, action) in [(1, 'T'), (2, 't'), (3, 't')] {
        let apc = format!("\x1b_Ga={action},C=1,s=512,v=256,o=z,i={id};{payload}\x1b\\");
        parser.advance(&mut term, apc.as_bytes());
    }
    assert_eq!(visible(&mut term)[0].id, 1);
    replies.0.take();
    parser.advance(&mut term, b"\x1b_Ga=p,i=2\x1b\\\x1b_Ga=p,i=3,C=1\x1b\\");
    let reply = replies.0.take();
    assert!(reply.contains("i=2;ENOENT:"), "{reply:?}");
    assert!(reply.contains("i=3;OK"));
    parser.advance(&mut term, b"\x1b_Ga=T,i=7,s=2,v=1,f=24,m=1;AAAA\x1b\\");
    parser.advance(&mut term, b"\x1b_Ga=d\x1b\\\x1b_Gm=0;AAAA\x1b\\");
    assert!(visible(&mut term).is_empty());
}
