use std::fmt::Write;
use std::str;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::{MAX_BYTES, Result};

const INVALID: &str = "EINVAL:invalid control data";
const LETTERS: &[u8] = b"adote";
const KEYS: &[u8] = b"aqeftsvSOiIpomNxywhXYcrCUzPQHVd";

/// Wire keys are case sensitive. The signed keys retain their two's-complement bits.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Command {
    values: [u32; KEYS.len()],
    chunk: bool,
    quiet_set: bool,
}

impl Command {
    pub(super) fn parse(header: &[u8]) -> Result<Self> {
        let mut cmd = Self::default();
        if header.is_empty() {
            return Ok(cmd);
        }
        cmd.chunk = true;
        for entry in header.split(|&b| b == b',') {
            let &[key, b'=', ref bytes @ ..] = entry else { return Err(INVALID) };
            let Some(index) = KEYS.iter().position(|&k| k == key) else { continue };
            let value = if LETTERS.contains(&key) {
                match bytes {
                    [letter] if letter.is_ascii_alphabetic() => u32::from(*letter),
                    _ => return Err(INVALID),
                }
            } else {
                let text = str::from_utf8(bytes).map_err(|_| INVALID)?;
                if matches!(key, b'z' | b'H' | b'V') {
                    text.parse::<i32>().map_err(|_| INVALID)? as u32
                } else {
                    text.parse::<u32>().map_err(|_| INVALID)?
                }
            };
            cmd.values[index] = value;
            cmd.chunk &= matches!(key, b'm' | b'q') || key == b'a' && value == u32::from(b'f');
            cmd.quiet_set |= key == b'q';
        }
        Ok(cmd)
    }

    pub(super) fn get(&self, key: u8) -> u32 {
        KEYS.iter().position(|&k| k == key).map_or(0, |index| self.values[index])
    }

    pub(super) fn action(&self) -> u8 {
        match self.get(b'a') as u8 {
            0 => b't',
            action => action,
        }
    }

    pub(super) fn feature_query(&self) -> bool {
        self.action() == b'q' && self.get(b'e') != 0
    }

    fn features(&self, reply: &mut String) {
        let action = self.get(b'e') as u8;
        let supported: &[u8] = match action {
            b't' | b'q' => b"fsvpoN",
            b'T' => b"fsvpoNxywhXYcrCUzPQHV",
            b'p' => b"pxywhXYcrCUzPQHV",
            b'd' => b"dpxyzr",
            b'f' => b"fsvoNxycrzXY",
            b'a' => b"srzcv",
            b'c' => b"crxywhXYC",
            _ => return,
        };
        let _ = write!(reply, ",e={}", char::from(action));
        for &key in supported {
            let value = self.get(key);
            if value == 0 {
                continue;
            }
            let letter = value as u8;
            match key {
                b'f' if !matches!(value, 8 | 16 | 24 | 100)
                    || action == b'f' && matches!(value, 8 | 16) =>
                {
                    continue;
                },
                b'o' if letter != b'z' => continue,
                b'd' if !b"aincfpqrxyz".contains(&letter.to_ascii_lowercase())
                    || letter == b'a' =>
                {
                    continue;
                },
                b'U' | b'C' | b'N' if value != 1 => continue,
                b'X' if action == b'f' && value != 1 => continue,
                b's' if action == b'a' && value > 3 => continue,
                _ => (),
            }
            let _ = write!(reply, ",{}=", char::from(key));
            if LETTERS.contains(&key) {
                reply.push(char::from(letter));
            } else if matches!(key, b'z' | b'H' | b'V') {
                let _ = write!(reply, "{}", value as i32);
            } else {
                let _ = write!(reply, "{value}");
            }
        }
    }

    pub(super) fn reply(&self, id: u32, result: Result<()>) -> Option<String> {
        let number = self.get(b'I');
        let quiet = self.get(b'q');
        if (self.get(b'i') == 0 && number == 0)
            || quiet >= 2
            || quiet == 1 && result.is_ok()
            || self.action() == b'd' && result.is_ok()
        {
            return None;
        }
        let mut reply = format!("\x1b_Gi={id}");
        if number != 0 {
            let _ = write!(reply, ",I={number}");
        }
        if self.feature_query() {
            self.features(&mut reply);
        } else if self.get(b'p') != 0 {
            let _ = write!(reply, ",p={}", self.get(b'p'));
        }
        reply.push(';');
        reply.push_str(result.err().unwrap_or("OK"));
        reply.push_str("\x1b\\");
        Some(reply)
    }
}

/// At most one direct upload can be in flight per screen. Decode each chunk straight into
/// the transfer buffer; never keep the base64 copy of the complete image.
#[derive(Debug)]
pub(super) struct Upload {
    pub cmd: Command,
    pub data: Vec<u8>,
}

impl Upload {
    pub fn append(&mut self, payload: &[u8], limit: usize) -> Result<()> {
        let offset = self.data.len();
        let end = offset + payload.len().div_ceil(4) * 3;
        if payload.len() > 4096 || end > limit.min(MAX_BYTES) + 2 {
            return Err("EFBIG:image transfer too large");
        }
        // Cap geometric Vec growth at the transfer budget even for many small chunks.
        if end > self.data.capacity() && self.data.capacity() * 2 > limit.min(MAX_BYTES) {
            self.data.reserve_exact(limit.min(MAX_BYTES) + 2 - offset);
        }
        self.data.resize(end, 0);
        let written = STANDARD
            .decode_slice(payload, &mut self.data[offset..])
            .map_err(|_| "EINVAL:invalid base64")?;
        self.data.truncate(offset + written);
        Ok(())
    }
}

/// Collect the transfer. Preserve the original identifiers and quiet policy across chunks.
pub(super) fn receive(
    pending: &mut Option<Upload>,
    mut cmd: Command,
    payload: &[u8],
    limit: usize,
) -> Option<(Command, Result<Option<Vec<u8>>>)> {
    if cmd.feature_query() {
        return Some((cmd, Ok(None)));
    }
    let previous = pending.take();
    if !matches!(cmd.action(), b't' | b'T' | b'q' | b'f') {
        return Some((cmd, Ok(None)));
    }
    let more = cmd.get(b'm');
    let continuation = cmd.chunk;
    let mut upload = match previous {
        Some(mut upload) if continuation => {
            if cmd.quiet_set {
                let quiet = KEYS.iter().position(|&k| k == b'q').unwrap();
                upload.cmd.values[quiet] = cmd.get(b'q');
            }
            cmd = upload.cmd;
            upload
        },
        _ => Upload { cmd, data: Vec::new() },
    };
    let result = if !matches!(cmd.get(b't') as u8, 0 | b'd') {
        Err("ENOTSUP:only direct transmission is supported")
    } else if more > 1 || more == 1 && (payload.is_empty() || payload.ends_with(b"=")) {
        Err("EINVAL:invalid chunk")
    } else {
        upload.append(payload, limit)
    };
    match result {
        Err(error) => Some((cmd, Err(error))),
        Ok(()) if more != 0 => {
            *pending = Some(upload);
            None
        },
        Ok(()) => Some((cmd, Ok(Some(upload.data)))),
    }
}
