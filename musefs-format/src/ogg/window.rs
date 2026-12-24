//! The CRC of any page in a window of a file, for the searches that meet many places
//! where one might start.

use super::crc::{crc_shift_zeros, crc32, crc32_update};
use super::page::parse_page;

/// The CRC state at every byte of a window, from one pass over it.
///
/// Audio may hold any number of things that pass for a page's opening, and only the CRC
/// tells them from one. Read out of these, each costs a few dozen steps, however long a
/// page it claims to be.
pub struct PageCrcs {
    states: Vec<u32>,
}

impl PageCrcs {
    #[must_use]
    pub fn new(window: &[u8]) -> Self {
        let mut state = 0;
        let mut states = vec![0; window.len() + 1];
        for (after, byte) in states[1..].iter_mut().zip(window) {
            state = crc32_update(state, std::slice::from_ref(byte));
            *after = state;
        }
        Self { states }
    }

    /// Is there a page at `start` in `window`, whole and with a valid CRC? `window` is
    /// the one this was made from.
    #[must_use]
    pub fn page_ok(&self, window: &[u8], start: usize) -> bool {
        let Ok(page) = parse_page(window, start) else {
            return false;
        };
        let len = page.total_len();
        let Some(&end) = self.states.get(start + len) else {
            return false;
        };
        // What came before the page is taken out of the state at its end, and so is its
        // CRC field, which counts as zeros.
        let field = crc32(&page.crc.to_le_bytes());
        let crc = end ^ crc_shift_zeros(self.states[start], len) ^ crc_shift_zeros(field, len - 26);
        crc == page.crc
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ogg::page::lace_packet;
    use crate::ogg::verify_page_crc;

    #[test]
    fn every_place_in_a_window_is_judged_as_the_page_there_alone() {
        let page = |seq, len: usize| lace_packet(7, seq, false, 0, &vec![0xA5; len]).0;
        let mut damaged = page(3, 300);
        damaged[200] ^= 1;
        let pages = [
            page(0, 0),
            page(1, 700),
            damaged,
            page(4, 60_000),
            page(5, 9),
        ];
        let window = [&b"front"[..], &pages.concat()].concat();
        let crcs = PageCrcs::new(&window);
        let found: Vec<usize> = (0..=window.len())
            .filter(|&at| crcs.page_ok(&window, at))
            .collect();
        let alone: Vec<usize> = (0..window.len())
            .filter(|&at| verify_page_crc(&window[at..]).unwrap_or(false))
            .collect();
        assert_eq!(found, alone);
        assert_eq!(found.len(), 4);
        // One that the window cuts short.
        let cut = &window[..window.len() - 1];
        assert!(!PageCrcs::new(cut).page_ok(cut, found[3]));
    }
}
