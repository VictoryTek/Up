//! The one rule for package names that end up on a command line.

/// True if `name` is 1..=255 bytes of ASCII alphanumerics, `-`, `.`, `_`, or
/// one of the backend's `extra` characters. None of these is special to a shell.
pub(crate) fn is_valid_package_name(name: &str, extra: &[char]) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_') || extra.contains(&c)
        })
}

#[cfg(test)]
mod tests {
    use super::is_valid_package_name;

    #[test]
    fn accepts_real_package_names() {
        assert!(is_valid_package_name("htop", &[]));
        assert!(is_valid_package_name("libstdc++6", &['+']));
        assert!(is_valid_package_name("python@3.12", &['+', '@', '/']));
        assert!(is_valid_package_name("libc6:amd64", &['+', ':']));
    }

    #[test]
    fn extras_are_per_backend() {
        assert!(!is_valid_package_name("libc6:amd64", &['+']));
        assert!(!is_valid_package_name("python@3.12", &[]));
    }

    #[test]
    fn rejects_unsafe_names() {
        let long = "a".repeat(256);
        for name in ["", &long, "a b", "a;id", "$(id)", "a\nb", "a'b"] {
            assert!(!is_valid_package_name(name, &['+']), "{name:?}");
        }
        assert!(is_valid_package_name(&"a".repeat(255), &[]));
    }
}
