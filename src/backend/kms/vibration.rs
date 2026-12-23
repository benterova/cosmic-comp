// SPDX-License-Identifier: GPL-3.0-only

//! Short vibrations as an answer to touch gestures.
//!
//! The kernel offers a vibration motor as an input device with force feedback. It is opened
//! through the session like every other input device, so this needs no daemon and no permissions
//! of its own. Without a motor nothing happens.

use rustix::{fs::OFlags, ioctl};
use smithay::backend::session::{Session, libseat::LibSeatSession};
use std::{
    ffi::c_long,
    fs,
    os::fd::{AsFd, OwnedFd},
    path::PathBuf,
    time::Duration,
};
use tracing::{debug, warn};

const EV_FF: u16 = 0x15;
const FF_RUMBLE: u16 = 0x50;

/// `struct ff_effect` from linux/input.h with the rumble member of its union
#[repr(C)]
struct Effect {
    kind: u16,
    id: i16,
    direction: u16,
    trigger: [u16; 2],
    /// Length and delay in milliseconds
    replay: [u16; 2],
    rumble: Rumble,
}

#[repr(C)]
union Rumble {
    /// Strong and weak motor
    magnitude: [u16; 2],
    /// The largest member ends with a pointer, which sets the size and the alignment.
    _size: [usize; 4],
}

/// `struct input_event`
#[repr(C)]
struct Event {
    time: [c_long; 2],
    kind: u16,
    code: u16,
    value: i32,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Effect>() == 48 && size_of::<Event>() == 24);

/// `EVIOCSFF`
const UPLOAD: ioctl::Opcode = ioctl::opcode::write::<Effect>(b'E', 0x80);

/// Whether bit `bit` is set in a bitmap as sysfs prints it: words in hexadecimal, highest first.
fn has_bit(bitmap: &str, bit: usize) -> bool {
    let word_bits = usize::BITS as usize;
    bitmap
        .split_whitespace()
        .rev()
        .nth(bit / word_bits)
        .and_then(|word| usize::from_str_radix(word, 16).ok())
        .is_some_and(|word| word >> (bit % word_bits) & 1 == 1)
}

/// A device that can vibrate and has no buttons. Game controllers can vibrate as well, but lie
/// somewhere else.
fn find_motor() -> Option<PathBuf> {
    fs::read_dir("/sys/class/input")
        .ok()?
        .flatten()
        .find(|entry| {
            let read = |name: &str| {
                fs::read_to_string(entry.path().join("device/capabilities").join(name))
                    .unwrap_or_default()
            };
            entry.file_name().as_encoded_bytes().starts_with(b"event")
                && has_bit(&read("ff"), FF_RUMBLE as usize)
                && read("key").trim() == "0"
        })
        .map(|entry| PathBuf::from("/dev/input").join(entry.file_name()))
}

#[derive(Debug, Default)]
pub struct Vibration {
    /// The device and the effect stored in it. Closing the device would end the effect.
    motor: Option<(OwnedFd, i16)>,
}

impl Vibration {
    pub fn play(&mut self, session: &mut LibSeatSession, duration: Duration) {
        if self.motor.is_none() {
            let Some(path) = find_motor() else {
                return;
            };
            match session.open(&path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK) {
                Ok(fd) => self.motor = Some((fd, -1)),
                Err(err) => {
                    debug!(?path, ?err, "Unable to open the vibration motor");
                    return;
                }
            }
        }
        let Some((fd, id)) = self.motor.as_mut() else {
            return;
        };
        if let Err(err) = play(fd, id, duration) {
            warn!(?err, "Unable to vibrate");
            self.close(session);
        }
    }

    /// Give the device back, for example when the session is paused.
    pub fn close(&mut self, session: &mut LibSeatSession) {
        if let Some((fd, _)) = self.motor.take() {
            let _ = session.close(fd);
        }
    }
}

/// `id` is -1 for a new effect, the kernel then sets it.
fn play(fd: impl AsFd, id: &mut i16, duration: Duration) -> rustix::io::Result<()> {
    let mut effect = Effect {
        kind: FF_RUMBLE,
        id: *id,
        direction: 0,
        trigger: [0; 2],
        replay: [duration.as_millis().min(1000) as u16, 0],
        rumble: Rumble { _size: [0; 4] },
    };
    effect.rumble.magnitude = [0xc000; 2];
    // SAFETY: `UPLOAD` reads a `struct ff_effect` and writes its id, `Effect` has its layout.
    unsafe { ioctl::ioctl(&fd, ioctl::Updater::<UPLOAD, Effect>::new(&mut effect))? };
    *id = effect.id;

    let event = Event {
        time: [0; 2],
        kind: EV_FF,
        code: effect.id as u16,
        value: 1,
    };
    // SAFETY: `Event` has no padding and any byte is a valid `u8`.
    let bytes =
        unsafe { std::slice::from_raw_parts((&raw const event).cast::<u8>(), size_of::<Event>()) };
    rustix::io::write(&fd, bytes).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn reads_capabilities() {
        // Bits 0x50, 0x51, 0x58 to 0x5a and 0x60, as gpio-vibra and others have them
        assert!(has_bit("107030000 0\n", 0x50));
        assert!(!has_bit("107030000 0\n", 0x52));
        assert!(!has_bit("0\n", 0x50));
        assert!(!has_bit("", 0x50));
        assert!(!has_bit("no number", 0));
        assert!(has_bit("1", 0));
    }
}
