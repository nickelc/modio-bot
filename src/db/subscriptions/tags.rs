use std::collections::BTreeMap;
use std::fmt::{self, Write};

use diesel::backend::Backend;
use diesel::deserialize::{self, FromSql, FromSqlRow};
use diesel::expression::AsExpression;
use diesel::serialize::{self, ToSql};
use diesel::sql_types::Text;
use diesel::sqlite::Sqlite;
use modio::types::games::TagOption;

#[derive(Default, PartialEq, AsExpression, FromSqlRow)]
#[diesel(sql_type = Text)]
pub struct Tags(pub BTreeMap<String, TagKind>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    Normal,
    Hidden,
    Negative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormattedTag<'a> {
    name: &'a str,
    kind: TagKind,
}

impl FormattedTag<'_> {
    fn formatted_len(self) -> usize {
        self.kind.formatted_len(self.name)
    }

    pub fn write_to(self, buf: &mut String) {
        self.kind.write_to(self.name, buf);
    }
}

impl fmt::Display for FormattedTag<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            TagKind::Normal => {}
            TagKind::Hidden => f.write_char('*')?,
            TagKind::Negative => f.write_char('-')?,
        }
        f.write_str(self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTagsError<'a> {
    pub invalid_tags: Vec<&'a str>,
    pub available_tags: Vec<&'a str>,
}

impl fmt::Display for InvalidTagsError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn write_joined(f: &mut fmt::Formatter<'_>, items: &[&str], sep: &str) -> fmt::Result {
            let mut it = items.iter();
            if let Some(first) = it.next() {
                f.write_str(first)?;
                for item in it {
                    f.write_str(sep)?;
                    f.write_str(item)?;
                }
            }
            Ok(())
        }

        f.write_str("Invalid tags: ")?;
        write_joined(f, &self.invalid_tags, ", ")?;
        f.write_str("\nAvailable tags: ")?;
        write_joined(f, &self.available_tags, ", ")?;

        Ok(())
    }
}

impl std::error::Error for InvalidTagsError<'_> {}

impl TagKind {
    fn parse(s: &str) -> (String, TagKind) {
        if let Some(rest) = s.strip_prefix('*') {
            (rest.to_owned(), Self::Hidden)
        } else if let Some(rest) = s.strip_prefix('-') {
            (rest.to_owned(), Self::Negative)
        } else {
            (s.to_owned(), Self::Normal)
        }
    }

    fn formatted_len(self, name: &str) -> usize {
        match self {
            Self::Normal => name.len(),
            Self::Hidden | Self::Negative => name.len() + 1,
        }
    }

    fn write_to(self, name: &str, buf: &mut String) {
        match self {
            Self::Normal => {}
            Self::Hidden => buf.push('*'),
            Self::Negative => buf.push('-'),
        }
        buf.push_str(name);
    }
}

impl Tags {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Parses a single line of comma-separated values into [`Tags`].
    pub fn from_csv(s: &str) -> Self {
        let mut rdr = csv::ReaderBuilder::new()
            .has_headers(false)
            .trim(csv::Trim::All)
            .from_reader(s.as_bytes());
        let mut record = csv::StringRecord::new();
        match rdr.read_record(&mut record) {
            Ok(true) => record
                .iter()
                .filter(|s| !s.is_empty())
                .map(TagKind::parse)
                .collect(),
            _ => Tags::default(),
        }
    }

    /// Create tags from newline separated tags string.
    pub fn from_str(s: &str) -> Self {
        if s.is_empty() {
            return Self(BTreeMap::new());
        }

        s.lines()
            .filter(|line| !line.is_empty())
            .map(TagKind::parse)
            .collect()
    }

    pub fn as_string(&self) -> String {
        let mut it = self.formatted_tags();

        let Some(first) = it.next() else {
            return String::new();
        };

        let capacity = self
            .formatted_tags()
            .map(FormattedTag::formatted_len)
            .sum::<usize>()
            + (self.0.len() - 1);
        let mut s = String::with_capacity(capacity);
        first.write_to(&mut s);

        for tag in it {
            s.push('\n');
            tag.write_to(&mut s);
        }
        s
    }
}

impl Tags {
    /// Returns an iterator yielding each tag with its prefix (`*` or `-`),
    /// implementing `Display` with zero heap allocations.
    pub fn formatted_tags(&self) -> impl ExactSizeIterator<Item = FormattedTag<'_>> {
        self.0
            .iter()
            .map(|(name, &kind)| FormattedTag { name, kind })
    }

    /// Returns a sorted iterator of tag names matching any of the given `kinds`.
    pub fn by_kinds<'a>(&'a self, kinds: &'a [TagKind]) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(|(_, kind)| kinds.contains(kind))
            .map(|(name, _)| name.as_str())
    }

    /// Validates that all tags in `self` are allowed by `others`.
    ///
    /// A tag is valid if it exists in `others` and its [`TagKind`] matches:
    /// - [`TagKind::Normal`] in `others` allows [`TagKind::Normal`] or [`TagKind::Negative`].
    /// - [`TagKind::Hidden`] in `others` allows [`TagKind::Hidden`] or [`TagKind::Negative`].
    ///
    /// # Errors
    ///
    /// Returns an [`InvalidTagsError`] containing the invalid tag names and the
    /// sorted list of available tags from `others` if any tag in `self` is
    /// missing or has a mismatched [`TagKind`].
    ///
    /// Hidden tags from `others` are only included in [`InvalidTagsError::available_tags`]
    /// if `self` contains at least one [`TagKind::Hidden`] tag.
    pub fn validate_against<'a>(&'a self, others: &'a Self) -> Result<(), InvalidTagsError<'a>> {
        let mut invalid_tags = Vec::new();
        let mut attempted_hidden = false;

        for (tag, &sub_kind) in &self.0 {
            if sub_kind == TagKind::Hidden {
                attempted_hidden = true;
            }

            let is_valid = match others.0.get(tag) {
                Some(TagKind::Normal) => matches!(sub_kind, TagKind::Normal | TagKind::Negative),
                Some(TagKind::Hidden) => matches!(sub_kind, TagKind::Hidden | TagKind::Negative),
                Some(TagKind::Negative) | None => false,
            };

            if !is_valid {
                invalid_tags.push(tag.as_str());
            }
        }

        if invalid_tags.is_empty() {
            return Ok(());
        }

        let visible_kinds: &[TagKind] = if attempted_hidden {
            &[TagKind::Normal, TagKind::Hidden]
        } else {
            &[TagKind::Normal]
        };

        let available_tags = others.by_kinds(visible_kinds).collect();

        Err(InvalidTagsError {
            invalid_tags,
            available_tags,
        })
    }

    pub fn should_notify(&self, mod_tags: &[&str]) -> bool {
        self.0.iter().all(|(tag, kind)| {
            let is_present = mod_tags.iter().any(|m| *m == tag);
            match kind {
                TagKind::Negative => !is_present,
                TagKind::Normal | TagKind::Hidden => is_present,
            }
        })
    }
}

impl fmt::Debug for Tags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct DebugSet<'a>(&'a Tags);
        struct DebugTag<'a>(FormattedTag<'a>);

        impl fmt::Debug for DebugSet<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_set()
                    .entries(self.0.formatted_tags().map(DebugTag))
                    .finish()
            }
        }

        impl fmt::Debug for DebugTag<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        f.debug_tuple("Tags").field(&DebugSet(self)).finish()
    }
}

impl FromSql<Text, Sqlite> for Tags {
    fn from_sql(bytes: <Sqlite as Backend>::RawValue<'_>) -> deserialize::Result<Self> {
        let tags = <String as FromSql<Text, Sqlite>>::from_sql(bytes)?;
        Ok(Tags::from_str(&tags))
    }
}

impl ToSql<Text, Sqlite> for Tags {
    fn to_sql<'b>(&'b self, out: &mut serialize::Output<'b, '_, Sqlite>) -> serialize::Result {
        out.set_value(self.as_string());
        Ok(serialize::IsNull::No)
    }
}

impl FromIterator<(String, TagKind)> for Tags {
    fn from_iter<T: IntoIterator<Item = (String, TagKind)>>(iter: T) -> Self {
        Self(BTreeMap::from_iter(iter))
    }
}

impl FromIterator<TagOption> for Tags {
    fn from_iter<I: IntoIterator<Item = TagOption>>(iter: I) -> Self {
        let iter = iter.into_iter().flat_map(|opt| {
            let kind = if opt.hidden {
                TagKind::Hidden
            } else {
                TagKind::Normal
            };
            opt.tags.into_iter().map(move |t| (t, kind))
        });

        Self::from_iter(iter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_string_round_trip() {
        let tags = Tags::from_str("");
        assert_eq!(tags, Tags::default());
        assert_eq!(tags.as_string(), "");
    }

    #[test]
    fn single_tag_round_trip() {
        for input in ["rust", "*internal", "-nsfw"] {
            let tags = Tags::from_str(input);
            assert_eq!(tags.as_string(), input);
        }
    }

    #[test]
    fn sorts_tags_alphabetically_regardless_of_prefix() {
        let input = "-zebra\n*alpha\nmiddle";
        let tags = Tags::from_str(input);

        // BTreeMap sorts by tag name ("alpha" < "middle" < "zebra")
        assert_eq!(tags.as_string(), "*alpha\nmiddle\n-zebra");
    }

    #[test]
    fn ignores_blank_lines_and_handles_crlf() {
        let input = "\n\n*hidden\r\n\r\nnormal\n-negative\n\n";
        let tags = Tags::from_str(input);

        assert_eq!(tags.as_string(), "*hidden\n-negative\nnormal");
    }

    #[test]
    fn duplicate_tag_names_deduplicate_to_last_kind() {
        let input = "rust\n*rust\n-rust";
        let tags = Tags::from_str(input);

        assert_eq!(tags.as_string(), "-rust");
    }

    #[test]
    fn as_string_exact_capacity_matches_output_len() {
        let input = "normal\n*hidden\n-negative\nunicode_ümlaut";
        let tags = Tags::from_str(input);
        let serialized = tags.as_string();

        assert_eq!(serialized.len(), serialized.capacity());
        assert_eq!(serialized, "*hidden\n-negative\nnormal\nunicode_ümlaut");
    }

    #[test]
    fn idempotent_round_trip() {
        let initial = Tags::from_str("ui\n*debug\n-legacy\nmulti-word-tag");
        let once = initial.as_string();
        let twice = Tags::from_str(&once).as_string();

        assert_eq!(once, twice);
    }

    #[test]
    fn valid_normal_and_negative_tags_succeed() {
        let game_tags = Tags::from_str("rust\ncli\n*secret");
        let sub_tags = Tags::from_str("rust\n-cli");

        assert_eq!(sub_tags.validate_against(&game_tags), Ok(()));
    }

    #[test]
    fn valid_hidden_tag_succeeds_when_prefixed() {
        let game_tags = Tags::from_str("rust\n*secret");

        assert_eq!(
            Tags::from_str("rust\n*secret").validate_against(&game_tags),
            Ok(())
        );
        assert_eq!(
            Tags::from_str("rust\n-secret").validate_against(&game_tags),
            Ok(())
        );
    }

    #[test]
    fn normal_tag_matching_hidden_game_tag_fails_without_leaking_hidden_tags() {
        let game_tags = Tags::from_str("rust\ncli\n*secret");
        // User guessed "secret" without the `*` prefix
        let sub_tags = Tags::from_str("rust\nsecret");

        let err = sub_tags.validate_against(&game_tags).unwrap_err();
        assert_eq!(err.invalid_tags, vec!["secret"]);
        // `*secret` must NOT be revealed because the user didn't enter a Hidden tag
        assert_eq!(err.available_tags, vec!["cli", "rust"]);
    }

    #[test]
    fn invalid_hidden_tag_reveals_available_hidden_tags() {
        let game_tags = Tags::from_str("rust\ncli\n*secret");
        let sub_tags = Tags::from_str("rust\n*wrong_secret");

        let err = sub_tags.validate_against(&game_tags).unwrap_err();
        assert_eq!(err.invalid_tags, vec!["wrong_secret"]);
        // Available tags now include `secret` because user attempted a Hidden tag
        assert_eq!(err.available_tags, vec!["cli", "rust", "secret"]);
    }

    #[test]
    fn invalid_negative_tag_fails() {
        let game_tags = Tags::from_str("rust\ncli\n*secret");
        let sub_tags = Tags::from_str("-nonexistent");

        let err = sub_tags.validate_against(&game_tags).unwrap_err();
        assert_eq!(err.invalid_tags, vec!["nonexistent"]);
        assert_eq!(err.available_tags, vec!["cli", "rust"]);
    }

    #[test]
    fn formats_invalid_tags_error_display_correctly() {
        let game_tags = Tags::from_str("rust\ncli\n*secret");
        let sub_tags = Tags::from_str("foo\nbar");

        let err = sub_tags.validate_against(&game_tags).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Invalid tags: bar, foo\nAvailable tags: cli, rust"
        );
    }

    #[test]
    fn empty_subscription_tags_are_always_valid() {
        let game_tags = Tags::from_str("rust\ncli");
        let sub_tags = Tags::from_str("");

        assert_eq!(sub_tags.validate_against(&game_tags), Ok(()));
    }

    #[test]
    fn exact_match_normal_tags_notifies() {
        let sub_tags = Tags::from_str("rust\ncli");
        assert!(sub_tags.should_notify(&["rust", "cli"]));
    }

    #[test]
    fn superset_of_mod_tags_notifies() {
        let sub_tags = Tags::from_str("rust\ncli");
        assert!(sub_tags.should_notify(&["rust", "cli", "async", "linux"]));
    }

    #[test]
    fn missing_one_normal_tag_does_not_notify() {
        let sub_tags = Tags::from_str("rust\ncli");
        assert!(!sub_tags.should_notify(&["rust"]));
    }

    #[test]
    fn hidden_tags_are_required_just_like_normal_tags() {
        let sub_tags = Tags::from_str("rust\n*internal");
        assert!(sub_tags.should_notify(&["rust", "internal"]));
        assert!(!sub_tags.should_notify(&["rust"]));
    }

    #[test]
    fn negative_tag_blocks_even_when_all_positive_tags_match() {
        let sub_tags = Tags::from_str("rust\n*internal\n-nsfw\n-beta");
        assert!(!sub_tags.should_notify(&["rust", "internal", "beta"]));
    }

    #[test]
    fn notifies_when_all_positive_match_and_no_negative_match() {
        let sub_tags = Tags::from_str("rust\n*internal\n-nsfw\n-beta");
        assert!(sub_tags.should_notify(&["rust", "internal", "stable"]));
    }

    #[test]
    fn only_negative_tags_notifies_unless_blocked() {
        let sub_tags = Tags::from_str("-nsfw\n-alpha");
        assert!(sub_tags.should_notify(&["rust", "stable"]));
        assert!(!sub_tags.should_notify(&["rust", "alpha"]));
    }

    #[test]
    fn empty_mod_tags_fails_when_positive_tags_required() {
        let sub_tags = Tags::from_str("rust");
        let empty: [&str; 0] = [];
        assert!(!sub_tags.should_notify(&empty));
    }

    #[test]
    fn empty_subscription_tags_always_notifies() {
        let sub_tags = Tags::from_str("");
        assert!(sub_tags.should_notify(&["rust"]));
        let empty: [&str; 0] = [];
        assert!(sub_tags.should_notify(&empty));
    }
}
