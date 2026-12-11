//! Output parser engine for plugin backends.
//!
//! Interprets command output according to the parser definitions in YAML descriptors.

use super::descriptor::ParserDef;
use regex::Regex;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Compile each descriptor pattern once; `None` marks an invalid one.
fn cached_regex(pattern: &str) -> Option<Regex> {
    static CACHE: LazyLock<Mutex<HashMap<String, Option<Regex>>>> = LazyLock::new(Mutex::default);
    CACHE
        .lock()
        .expect("regex cache mutex poisoned")
        .entry(pattern.to_string())
        .or_insert_with(|| Regex::new(pattern).ok())
        .clone()
}

/// Apply a parser definition to command output and return a count result.
/// Used by update and cleanup operations to determine how many packages were affected.
pub fn apply_parser_count(parser: &ParserDef, output: &str) -> usize {
    match parser {
        ParserDef::RegexCount { pattern } => match cached_regex(pattern) {
            Some(re) => output.lines().filter(|line| re.is_match(line)).count(),
            None => 0,
        },
        ParserDef::LineCount { pattern } => {
            match cached_regex(pattern) {
                Some(re) => output.lines().filter(|line| re.is_match(line)).count(),
                None => {
                    // Fallback to simple prefix matching
                    output.lines().filter(|line| line.contains(pattern)).count()
                }
            }
        }
        ParserDef::LineField { skip_lines, .. } => {
            // Count non-empty lines after skipping headers
            output
                .lines()
                .skip(*skip_lines)
                .filter(|l| !l.trim().is_empty())
                .count()
        }
        ParserDef::ExitCode { .. } => {
            // Not applicable for count — the exit code is handled at a higher level
            0
        }
        _ => 0,
    }
}

/// Apply a parser definition to extract a list of package names from output.
/// Used by list_available to enumerate pending updates.
pub fn apply_parser_list(parser: &ParserDef, output: &str) -> Vec<String> {
    match parser {
        ParserDef::LineField {
            field_index,
            separator,
            skip_lines,
        } => output
            .lines()
            .skip(*skip_lines)
            .filter(|l| !l.trim().is_empty())
            .filter_map(|line| {
                let fields: Vec<&str> = if separator.is_empty() {
                    line.split_whitespace().collect()
                } else {
                    line.split(separator.as_str()).collect()
                };
                fields.get(*field_index).map(|f| f.trim().to_string())
            })
            .filter(|s| !s.is_empty())
            .collect(),
        ParserDef::RegexCount { pattern } => {
            // Use regex to find matching lines — each match is one item
            match cached_regex(pattern) {
                Some(re) => output
                    .lines()
                    .filter(|line| re.is_match(line))
                    .map(|line| line.trim().to_string())
                    .collect(),
                None => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// Apply a size parser to extract byte count from output.
/// Returns None if parsing fails.
pub fn apply_parser_size(parser: &ParserDef, output: &str) -> Option<u64> {
    match parser {
        ParserDef::SizeRegex {
            pattern,
            unit_group,
        } => {
            let re = cached_regex(pattern)?;
            for line in output.lines() {
                if let Some(caps) = re.captures(line) {
                    if let Some(m) = caps.get(*unit_group) {
                        let value_str = m.as_str();
                        if let Ok(value) = value_str.parse::<f64>() {
                            // Try to detect unit from the surrounding text
                            let full_match = caps.get(0)?.as_str();
                            let multiplier = detect_size_multiplier(full_match);
                            return Some((value * multiplier) as u64);
                        }
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Detect the byte multiplier from a size string containing unit indicators.
fn detect_size_multiplier(text: &str) -> f64 {
    let lower = text.to_ascii_lowercase();
    if lower.contains("gib") || lower.contains("gb") {
        1024.0 * 1024.0 * 1024.0
    } else if lower.contains("mib") || lower.contains("mb") {
        1024.0 * 1024.0
    } else if lower.contains("kib") || lower.contains("kb") {
        1024.0
    } else {
        1.0 // assume bytes
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_parser_count, cached_regex, ParserDef};

    #[test]
    fn caches_valid_and_invalid_patterns() {
        for _ in 0..2 {
            assert!(cached_regex(r"^\d+$").unwrap().is_match("42"));
            assert!(cached_regex("(").is_none());
        }
    }

    #[test]
    fn line_count_falls_back_to_substring_for_invalid_regex() {
        let parser = ParserDef::LineCount {
            pattern: "(".into(),
        };
        assert_eq!(apply_parser_count(&parser, "a (b)\nc\n"), 1);
    }
}
