use regress::Regex;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

#[derive(Debug)]
struct RegexLiteralInner {
    regex: Regex,
    pattern: String, // Store the original pattern string for comparisons
    case_insensitive: bool,
    multi_line: bool,
}

#[derive(Debug, Clone)]
pub struct RegexLiteral {
    inner: Arc<RegexLiteralInner>,
}

impl RegexLiteral {
    /// Create a new `RegexLiteral` with optional case-insensitive and multiline flags.
    pub fn new(
        pattern: &str,
        case_insensitive: bool,
        multi_line: bool,
    ) -> Result<Self, regress::Error> {
        // Add flags to the pattern string as needed
        let mut flags = String::new();
        if case_insensitive {
            flags.push('i');
        }
        if multi_line {
            flags.push('m');
        }
        let regex = Regex::with_flags(pattern, flags.as_str())?;
        Ok(Self {
            inner: Arc::new(RegexLiteralInner {
                regex,
                pattern: pattern.to_string(),
                case_insensitive,
                multi_line,
            }),
        })
    }

    /// Check if the regex pattern matches a given text.
    #[cfg(test)]
    pub fn is_match(&self, text: &str) -> bool {
        self.inner.regex.find(text).is_some()
    }

    /// Retrieve the original pattern string for display purposes.
    pub fn as_pattern(&self) -> &str {
        &self.inner.pattern
    }

    /// Get a reference to the inner `regress::Regex`.
    pub fn get_regex(&self) -> &Regex {
        &self.inner.regex
    }
}

impl Deref for RegexLiteral {
    type Target = Regex;

    fn deref(&self) -> &Self::Target {
        &self.inner.regex
    }
}

impl PartialEq for RegexLiteral {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
            || (self.inner.pattern == other.inner.pattern
                && self.inner.case_insensitive == other.inner.case_insensitive
                && self.inner.multi_line == other.inner.multi_line)
    }
}

impl Eq for RegexLiteral {}

impl Hash for RegexLiteral {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.inner.pattern.hash(state);
        self.inner.case_insensitive.hash(state);
        self.inner.multi_line.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;
    use std::collections::HashSet;

    fn hash_of(r: &RegexLiteral) -> u64 {
        let mut hasher = DefaultHasher::new();
        r.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn regex_literal_eq_and_hash_include_flags() {
        let plain = RegexLiteral::new("a", false, false).unwrap();
        let plain_dup = RegexLiteral::new("a", false, false).unwrap();
        let ci = RegexLiteral::new("a", true, false).unwrap();
        let ml = RegexLiteral::new("a", false, true).unwrap();
        let both = RegexLiteral::new("a", true, true).unwrap();
        let other_pattern = RegexLiteral::new("b", false, false).unwrap();

        assert_eq!(plain, plain_dup);
        assert_eq!(hash_of(&plain), hash_of(&plain_dup));

        assert_ne!(plain, ci);
        assert_ne!(plain, ml);
        assert_ne!(plain, both);
        assert_ne!(ci, ml);
        assert_ne!(ci, both);
        assert_ne!(ml, both);
        assert_ne!(plain, other_pattern);

        assert_ne!(hash_of(&plain), hash_of(&ci));
        assert_ne!(hash_of(&plain), hash_of(&ml));
        assert_ne!(hash_of(&ci), hash_of(&both));
        assert_ne!(hash_of(&ml), hash_of(&both));

        let set: HashSet<RegexLiteral> = [plain, plain_dup, ci, ml, both].into_iter().collect();
        assert_eq!(set.len(), 4);
    }
}
