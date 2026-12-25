//! Judging and suggesting passphrases.

use zeroize::Zeroizing;

/// Guesses, as a power of ten, that a passphrase has to withstand. Anyone who
/// gets a copy of the repository can guess for as long as they like. At a
/// thousand guesses a second this is about 30 years.
const REQUIRED: f64 = 12.0;

/// How close a passphrase is to being strong enough, from 0 to 1.
pub fn strength(passphrase: &str) -> f32 {
    if passphrase.is_empty() {
        return 0.0;
    }
    let guesses = zxcvbn::zxcvbn(passphrase, &["ghvault", "github"]).guesses_log10();
    (guesses / REQUIRED).clamp(0.0, 1.0) as f32
}

pub fn is_strong(passphrase: &str) -> bool {
    strength(passphrase) >= 1.0
}

/// Seven random words, worth 77 bits.
pub fn suggest() -> Option<Zeroizing<String>> {
    let words = bip39::Language::English.word_list();
    let mut random = Zeroizing::new([0u8; 14]);
    getrandom::fill(random.as_mut_slice()).ok()?;
    // Longest word is 8 letters, so this never has to grow.
    let mut out = Zeroizing::new(String::with_capacity(64));
    for pair in random.as_chunks::<2>().0 {
        if !out.is_empty() {
            out.push(' ');
        }
        // 2048 words divide 65536 evenly, so every word is equally likely.
        out.push_str(words[usize::from(u16::from_le_bytes(*pair)) % words.len()]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_passphrases_are_refused_and_suggestions_accepted() {
        for weak in [
            "",
            "password",
            "Tr0ub4dor&3",
            "ghvault2026",
            "aaaaaaaaaaaaaaaaaaaaaaaa",
        ] {
            assert!(!is_strong(weak), "{weak}");
        }
        let (a, b) = (suggest().unwrap(), suggest().unwrap());
        assert!(is_strong(&a) && is_strong(&b));
        assert_eq!(a.split(' ').count(), 7);
        assert_ne!(*a, *b);
    }
}
