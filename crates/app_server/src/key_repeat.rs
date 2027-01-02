//! Key repeat, made by app_server for the clients that take it.
//!
//! A key held down repeats. Until wl_keyboard version 10 each client did
//! that itself, from a timer started at the press it was sent: and a
//! client's timer can't know of a release its compositor hasn't sent
//! yet. When app_server's loop was held 316 ms just after a press (in
//! the graphics driver, 2026-11-16), the release reached the client past
//! its 300 ms repeat delay, and the letter was typed twice (Ben:
//! "sunbursst"). The hold's cause is gone (HACKING, "Windows' buffers
//! stay in memory"); this takes away what any hold could do.
//!
//! From version 10 the compositor may do the repeating: it tells such a
//! keyboard a repeat rate of 0, and sends key events in the "repeated"
//! state (`KeyboardHandle::make_repeats`, Olo's in smithay). app_server
//! does, for every client whose keyboard is of that version (Olo's kit;
//! the others repeat by their own timers as before).
//!
//! What repeats is the last key that repeats sent to a client and still
//! down there (`KeyboardHandle::repeatable`, kept where every key
//! reaches a client, whatever grab sent it), and a repeat is sent only
//! at the end of a turn of the loop in which its timer came due
//! (`insert_idle`): after whatever input had waited with it. A release
//! that waited behind a hold is therefore always handled first, and
//! ends the repeating before a repeat is sent, however late the timer
//! fired; and a key still down after a hold repeats on from then, with
//! no burst for the time missed.
//!
//! A viewer that sends a person's keys on to another app_server (an
//! Agent Screen's) makes the repeats of those keys itself
//! (`Request::OwnRepeats`). The person's own app_server repeats each key
//! held and knows when it is let go. Repeated here as well, by a timer
//! counting from when the press arrived, a key whose release was held up
//! on its way (the viewer busy) was typed again. The timer never repeats
//! a key such a connection pressed; each `SyntheticEvent::Repeat` the
//! connection sends for it is one repeat, sent as the timer's are. The
//! IPC handler names the connection while it makes that connection's
//! events (`by_owner`), with the key it presses, and a key that starts
//! repeating then is that connection's to repeat (`owned`), until another
//! key takes over or none repeats. A `Repeat` names the key the
//! connection pressed, which the screen's keymap may have sent on as
//! another (⌥⌫ as Ctrl+Backspace in the Mac profile): it repeats
//! whichever key that press made.

use std::{
    rc::{Rc, Weak},
    time::{Duration, Instant},
};

use smithay::{
    input::keyboard::{KeyboardHandle, Keycode},
    reexports::calloop::{
        RegistrationToken,
        timer::{TimeoutAction, Timer},
    },
    utils::SERIAL_COUNTER,
};

use crate::{
    ipc::Conn,
    state::{AnvilState, Backend},
};

/// The key repeating, if one is: its code and its press's time (the
/// keyboard's clock, milliseconds), which tell one press of a key from
/// its next.
type Key = (Keycode, u32);

#[derive(Debug, Default)]
pub struct KeyRepeat {
    armed: Option<(Key, RegistrationToken)>,
    /// When the next repeat is due.
    due: Option<Instant>,
    /// The connection whose synthetic event is being made now, where it
    /// makes its keys' repeats itself (`Request::OwnRepeats`), and the key
    /// the event presses, if it presses one (an evdev code): set by the
    /// IPC handler before the event reaches the seat, and cleared after.
    pub(crate) by_owner: Option<(Weak<Conn>, Option<u32>)>,
    /// The key repeating, where the connection that pressed it makes its
    /// repeats: that connection, and the key it pressed (which the keymap
    /// may have sent on as the key repeating).
    owned: Option<(Key, Weak<Conn>, Option<u32>)>,
    /// How many repeats were sent (the tests', and `{"type":"timings"}`'s).
    pub sent: u64,
}

/// When the repeat after the one due at `due` is due, `every` on; from
/// now, where that is past already (the loop was held): no burst for the
/// time missed.
pub fn next_due(due: Instant, now: Instant, every: Duration) -> Instant {
    let next = due + every;
    if next > now { next } else { now + every }
}

impl<BackendData: Backend> AnvilState<BackendData> {
    /// The key that would repeat changed (smithay's
    /// `SeatHandler::repeatable_key_changed`: asked with the keyboard's
    /// state locked, so nothing of the keyboard but `repeatable` here):
    /// its timer started for its first repeat, the repeat delay after
    /// its press was sent; the one before stopped. No timer for a key
    /// pressed by a connection that makes its keys' repeats itself.
    pub fn key_repeat_changed(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let now = keyboard.repeatable();
        let key = now.map(|(code, time, _)| (code, time));
        // (A key that starts repeating while such a connection's event is
        // made was pressed by it. Any other change ends its hold.)
        if let (Some(key), Some((owner, pressed))) = (key, &self.key_repeat.by_owner) {
            self.key_repeat.owned = Some((key, owner.clone(), *pressed));
        } else if self.key_repeat.owned.as_ref().is_some_and(|(owned, ..)| Some(*owned) != key) {
            self.key_repeat.owned = None;
        }
        if key == self.key_repeat.armed.as_ref().map(|(key, _)| *key) {
            return;
        }
        if let Some((_, timer)) = self.key_repeat.armed.take() {
            self.handle.remove(timer);
        }
        let (rate, delay) = (self.settings.keyboard.repeat_rate_hz, self.settings.keyboard.repeat_delay_ms);
        let Some((code, time, at)) = now.filter(|_| rate > 0 && self.key_repeat.owned.is_none()) else { return };
        let key = (code, time);
        let every = Duration::from_secs(1) / rate as u32;
        let due = at + Duration::from_millis(delay.max(0) as u64);
        self.key_repeat.due = Some(due);
        let timer = self.handle.insert_source(Timer::from_deadline(due), move |_, _, state| {
            // Sent at the end of this turn of the loop, after whatever
            // input waited with it: a release among it ends the
            // repeating first.
            state.handle.insert_idle(move |state| state.key_repeat_send(key));
            let now = Instant::now();
            let next = next_due(state.key_repeat.due.unwrap_or(now), now, every);
            state.key_repeat.due = Some(next);
            TimeoutAction::ToInstant(next)
        });
        match timer {
            Ok(timer) => self.key_repeat.armed = Some((key, timer)),
            Err(e) => tracing::warn!("no key repeat: its timer couldn't be made: {e}"),
        }
    }

    /// One repeat of `key`, if it is still the key repeating; its timer
    /// stopped where there's no one left to repeat it to.
    fn key_repeat_send(&mut self, key: Key) {
        if self.key_repeat.armed.as_ref().map(|(armed, _)| *armed) != Some(key) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let sent = keyboard.repeatable().filter(|(code, time, _)| (*code, *time) == key).is_some_and(|(_, time, at)| self.repeat_once(&keyboard, time, at));
        if !sent && let Some((_, timer)) = self.key_repeat.armed.take() {
            self.handle.remove(timer);
        }
    }

    /// One repeat of `key` (an evdev code), asked for by the connection
    /// named in `by_owner` (`SyntheticEvent::Repeat`): sent only where
    /// that connection's press of `key` made the key repeating now (the
    /// same key, or the one the keymap sent on for it). A repeat asked
    /// for after the release, or by any other connection, does nothing:
    /// the timer repeats every other key already.
    pub(crate) fn key_repeat_asked(&mut self, key: u32) {
        let Some(keyboard) = self.seat.get_keyboard() else { return };
        let Some((code, time, at)) = keyboard.repeatable() else { return };
        let theirs = match (&self.key_repeat.owned, &self.key_repeat.by_owner) {
            (Some((owned, owner, pressed)), Some((asker, _))) => *owned == (code, time) && owner.ptr_eq(asker) && pressed.map_or(key.checked_add(8) == Some(code.raw()), |pressed| pressed == key),
            _ => false,
        };
        if theirs {
            self.repeat_once(&keyboard, time, at);
        }
    }

    /// `conn` no longer makes its keys' repeats: it ended, or gave up its
    /// input (`Request::ReleaseInput`). A key of its still down repeats no
    /// more, as nobody is left to say when; its next presses, if any,
    /// repeat by the timer.
    pub fn key_repeat_forget(&mut self, conn: &Rc<Conn>) {
        self.ipc.own_repeats.retain(|who| !Rc::ptr_eq(who, conn));
        if self.key_repeat.owned.as_ref().is_some_and(|(_, owner, _)| owner.ptr_eq(&Rc::downgrade(conn))) {
            self.key_repeat.owned = None;
        }
    }

    /// One repeat of the key repeating now (pressed at `time` on the
    /// keyboard's clock, and sent on at `at`) to the keyboards of its
    /// client that take them, counted. False where none does.
    fn repeat_once(&mut self, keyboard: &KeyboardHandle<Self>, time: u32, at: Instant) -> bool {
        // (Its time on the keyboard's clock: its press's, and what has passed since.)
        let sent = keyboard.send_repeat(SERIAL_COUNTER.next_serial(), time.wrapping_add(at.elapsed().as_millis() as u32));
        if sent {
            self.key_repeat.sent += 1;
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Repeats keep their beat (the next one `every` after the last was
    /// due, however late its turn came), and after a hold go on from now
    /// with no burst for the time missed.
    #[test]
    fn repeats_keep_their_beat_and_never_burst() {
        let (start, every) = (Instant::now(), Duration::from_millis(28));
        // On time, or a little late: the beat kept.
        assert_eq!(next_due(start, start, every), start + every);
        assert_eq!(next_due(start, start + Duration::from_millis(9), every), start + every);
        // Held past several: one from now, not one for each missed.
        let after_hold = start + Duration::from_millis(500);
        assert_eq!(next_due(start, after_hold, every), after_hold + every);
        // (Exactly a beat late counts as missed too.)
        assert_eq!(next_due(start, start + every, every), start + every + every);
    }
}
