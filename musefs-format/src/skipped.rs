//! What a reader could not read of a file's metadata, for the log.

/// Notes on tags and pictures passed over. A crafted file can hold millions of bad
/// ones, so only the first few notes are kept, and the rest are counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Skipped {
    notes: Vec<String>,
    total: usize,
}

impl Skipped {
    /// Enough to tell what is wrong with a file.
    const KEPT: usize = 5;

    pub fn add(&mut self, note: impl FnOnce() -> String) {
        if self.total < Self::KEPT {
            self.notes.push(note());
        }
        self.total += 1;
    }

    pub fn extend(&mut self, later: Self) {
        self.total += later.total;
        self.notes.extend(later.notes);
        self.notes.truncate(Self::KEPT);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total == 0
    }
}

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.notes.join("; "))?;
        match self.total - self.notes.len() {
            0 => Ok(()),
            more => write!(f, "; and {more} more"),
        }
    }
}

/// A name out of a file, as a note can show it: printable, and not of any length.
pub(crate) fn shown(name: &[u8]) -> String {
    const LONGEST: usize = 40;
    match name.get(..LONGEST) {
        Some(start) if name.len() > LONGEST => format!("{}...", start.escape_ascii()),
        _ => name.escape_ascii().to_string(),
    }
}

#[cfg(test)]
impl Skipped {
    /// The notes, which must be all there were.
    pub fn all(&self) -> Vec<String> {
        assert_eq!(self.notes.len(), self.total);
        self.notes.clone()
    }
}

#[cfg(test)]
impl<const N: usize> PartialEq<[&str; N]> for Skipped {
    fn eq(&self, other: &[&str; N]) -> bool {
        self.all() == other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(notes: std::ops::Range<usize>) -> Skipped {
        let mut skipped = Skipped::default();
        for n in notes {
            skipped.add(|| n.to_string());
        }
        skipped
    }

    #[test]
    fn a_few_notes_are_kept_and_all_are_counted() {
        assert!(of(0..0).is_empty() && !of(0..1).is_empty());
        assert_eq!(of(0..5).to_string(), "0; 1; 2; 3; 4");
        assert_eq!(of(0..6).to_string(), "0; 1; 2; 3; 4; and 1 more");
        let mut unmade = of(0..5);
        unmade.add(|| panic!("it is not kept"));
        assert_eq!(unmade, of(0..6));
        for (first, later, sum) in [(0, 7, 7), (3, 4, 7), (6, 0, 6), (2, 2, 4), (6, 9, 15)] {
            let mut merged = of(0..first);
            merged.extend(of(first..first + later));
            assert_eq!(merged, of(0..sum), "{first} and {later}");
        }
    }

    #[test]
    fn a_name_is_shown_in_part_if_long() {
        assert_eq!(shown(b"\xA9n;"), "\\xa9n;");
        assert_eq!(shown(&[b'a'; 40]), "a".repeat(40));
        assert_eq!(shown(&[b'a'; 41]), "a".repeat(40) + "...");
    }
}
