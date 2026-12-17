//! Matching file names, and failing those their folders, against what is
//! typed in the search box.

/// What was typed: alternatives between `|`, any of which may hold, each
/// split into terms that must all hold.
pub struct Query {
    alternatives: Vec<Vec<Term>>,
}

enum Term {
    /// The letters appear in this order, not necessarily together.
    Fuzzy { letters: Vec<char>, typed: String, finder: memchr::memmem::Finder<'static> },
    /// `^text`: the name starts with this.
    Prefix(String),
    /// `!text`: the name does not contain this.
    Without(memchr::memmem::Finder<'static>),
    /// `is:video` and the like.
    Is(Kind),
    /// `>10mb` or `<1gb`: larger than, or smaller than, this many bytes.
    Size { larger: bool, bytes: u64 },
}

#[derive(Clone, Copy)]
enum Kind {
    Video,
    /// A sound alone: also a `video`, as the player plays it.
    Audio,
    Image,
    Gif,
    Marked,
    /// A video that has, or has not yet, been watched.
    Seen,
    Unseen,
    /// What a triage has decided about it, or that it has not.
    Kept,
    Rejected,
    Undecided,
}

/// What a query is matched against.
pub struct Facts<'a> {
    pub name: &'a str,
    pub video: bool,
    pub marked: bool,
    /// Whether it has been watched; only looked up when `Query::wants_seen`
    /// says so, and never so for a picture.
    pub seen: Option<bool>,
    /// What a triage has decided about it: kept, rejected, or neither.
    pub verdict: Option<crate::triage::Verdict>,
    /// The folder it is in, from the folder opened down, in lower case:
    /// asked for only of a file whose name does not have what was typed.
    pub folder: Option<&'a dyn Fn() -> std::rc::Rc<str>>,
    /// Size in bytes; only looked up when `Query::wants_size` says so.
    pub size: Option<u64>,
}

/// A size as typed: a number, then `b`, `kb`, `mb` or `gb` (or nothing,
/// for bytes).
fn parse_size(text: &str) -> Option<u64> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit: f64 = match &text[digits.len()..] {
        "" | "b" => 1.0,
        "k" | "kb" => 1024.0,
        "m" | "mb" => 1024.0 * 1024.0,
        "g" | "gb" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    let number: f64 = digits.parse().ok().filter(|number| *number >= 0.0)?;
    Some((number * unit) as u64)
}

impl Query {
    /// Terms are separated by spaces, and all must hold; `|` between some
    /// gives another set of them that will do as well: `beach #video |
    /// sunset`. Matching ignores case. A set with nothing in it, as after
    /// a `|` just typed, is no set at all.
    pub fn parse(text: &str) -> Query {
        let alternatives = text.split('|').map(Self::terms).filter(|terms| !terms.is_empty()).collect();
        Query { alternatives }
    }

    fn terms(text: &str) -> Vec<Term> {
        let mut terms: Vec<Term> = text
            .split_whitespace()
            .filter_map(|word| {
                let lower = word.to_lowercase();
                // One of these still being typed narrows nothing yet.
                // `#video` is the short way to write `is:video`.
                if let Some(kind) = lower.strip_prefix("is:").or_else(|| lower.strip_prefix('#')) {
                    return Some(Term::Is(match kind {
                        "video" => Kind::Video,
                        "audio" | "sound" | "music" => Kind::Audio,
                        "image" => Kind::Image,
                        "gif" => Kind::Gif,
                        "marked" => Kind::Marked,
                        "seen" => Kind::Seen,
                        "unseen" | "new" => Kind::Unseen,
                        "kept" => Kind::Kept,
                        "rejected" => Kind::Rejected,
                        "undecided" => Kind::Undecided,
                        _ => return None,
                    }));
                }
                if let Some(size) = lower.strip_prefix(['>', '<']) {
                    let bytes = parse_size(size)?;
                    return Some(Term::Size { larger: lower.starts_with('>'), bytes });
                }
                let (kind, rest) = match lower.chars().next() {
                    Some(mark @ ('^' | '!')) => (mark, lower[1..].to_string()),
                    _ => (' ', lower),
                };
                // A lone `^` or `!` is a term still being typed.
                (!rest.is_empty()).then(|| match kind {
                    '^' => Term::Prefix(rest),
                    '!' => Term::Without(memchr::memmem::Finder::new(rest.as_bytes()).into_owned()),
                    _ => {
                        let letters = rest.chars().collect();
                        let finder = memchr::memmem::Finder::new(rest.as_bytes()).into_owned();
                        Term::Fuzzy { letters, typed: rest, finder }
                    }
                })
            })
            .collect();
        // Evaluate O(1) boolean/prefix/exclusion filters before substring/fuzzy/folder scans.
        terms.sort_by_key(|t| match t {
            Term::Is(_) => 0u8,
            Term::Size { .. } => 1,
            Term::Prefix(_) => 2,
            Term::Without(_) => 3,
            Term::Fuzzy { .. } => 4,
        });
        terms
    }

    pub fn is_empty(&self) -> bool {
        self.alternatives.is_empty()
    }

    fn any_term(&self, wanted: impl Fn(&Term) -> bool) -> bool {
        self.alternatives.iter().flatten().any(wanted)
    }

    /// Whether any term asks whether a video was watched, which means
    /// looking each file up.
    pub fn wants_seen(&self) -> bool {
        self.any_term(|term| matches!(term, Term::Is(Kind::Seen | Kind::Unseen)))
    }

    /// Whether any term checks a file's triage verdict.
    pub fn wants_verdict(&self) -> bool {
        self.any_term(|term| matches!(term, Term::Is(Kind::Kept | Kind::Rejected | Kind::Undecided)))
    }

    /// Whether any term is a fuzzy text term (where a second loose pass could match).
    pub fn has_fuzzy(&self) -> bool {
        self.any_term(|term| matches!(term, Term::Fuzzy { .. }))
    }

    /// Whether any term compares sizes, which means looking each file up.
    pub fn wants_size(&self) -> bool {
        self.any_term(|term| matches!(term, Term::Size { .. }))
    }

    /// How well a file matches, higher being better, or `None` if it does
    /// not match at all: as well as the best of the alternatives it meets.
    pub fn score(&self, file: &Facts, loose: bool) -> Option<i32> {
        // Nothing asked yet: everything matches.
        if self.alternatives.is_empty() {
            return Some(0);
        }
        // Zero-allocation stack lowercasing for ASCII filenames <= 256 bytes
        // (virtually every file on disk).
        if file.name.is_ascii() && file.name.len() <= 256 {
            let mut buf = [0u8; 256];
            let len = file.name.len();
            for (dst, &src) in buf[..len].iter_mut().zip(file.name.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            // SAFETY: lowercasing ASCII bytes preserves valid UTF-8.
            let name = unsafe { std::str::from_utf8_unchecked(&buf[..len]) };
            return self.alternatives.iter().filter_map(|terms| Self::score_terms(terms, file, name, loose)).max();
        }
        let name = file.name.to_lowercase();
        self.alternatives.iter().filter_map(|terms| Self::score_terms(terms, file, &name, loose)).max()
    }

    fn score_terms(terms: &[Term], file: &Facts, name: &str, loose: bool) -> Option<i32> {
        let mut total = 0;
        for term in terms {
            total += match term {
                // In the name; or failing that, as typed, in where it is,
                // which counts for less than any match in a name.
                // Being together as typed, a match in a path is found the first
                // time through or not at all: not looked for again loosely.
                Term::Fuzzy { letters, typed, finder } => {
                    fuzzy(letters, typed, finder, name, loose).or_else(|| file.folder.filter(|_| !loose).and_then(|folder| in_path(typed, finder, &folder(), name)))?
                }
                Term::Prefix(start) => name.starts_with(start.as_str()).then_some(200)?,
                Term::Without(finder) => finder.find(name.as_bytes()).is_none().then_some(0)?,
                Term::Is(kind) => {
                    let is = match kind {
                        Kind::Video => file.video && !crate::files::is_audio(std::path::Path::new(file.name)),
                        Kind::Audio => file.video && crate::files::is_audio(std::path::Path::new(file.name)),
                        Kind::Image => !file.video,
                        Kind::Gif => name.ends_with(".gif"),
                        Kind::Marked => file.marked,
                        Kind::Seen => file.seen == Some(true),
                        Kind::Unseen => file.seen == Some(false),
                        Kind::Kept => file.verdict == Some(crate::triage::Verdict::Kept),
                        Kind::Rejected => file.verdict == Some(crate::triage::Verdict::Rejected),
                        Kind::Undecided => file.verdict.is_none(),
                    };
                    is.then_some(0)?
                }
                Term::Size { larger, bytes } => {
                    let size = file.size?;
                    (if *larger { size > *bytes } else { size < *bytes }).then_some(0)?
                }
            };
        }
        Some(total)
    }
}

/// Scores `letters` found together, as typed, in the path to a file: a
/// little more where a folder's name begins with them, and always less
/// than the least match in a name.
fn in_path(typed: &str, finder: &memchr::memmem::Finder<'_>, folder: &str, name: &str) -> Option<i32> {
    // Where it is found, and whether a word begins there.
    let found = |path: &str| finder.find(path.as_bytes()).map(|at| path[..at].chars().next_back().is_none_or(|c| !c.is_alphanumeric()));
    // In the folder; or, with a slash, across into the name.
    let starts = match found(folder) {
        Some(starts) => starts,
        None if typed.contains('/') && !folder.is_empty() => found(&format!("{folder}/{name}"))?,
        None => return None,
    };
    Some(if starts { 5 } else { 1 })
}

/// Scores `letters` within `name`: together as typed, or, when `loose`,
/// scattered through it in that order. Runs of adjacent
/// letters and matches at the start of the name or of a word count for more,
/// so that the closest names come first.
fn fuzzy(letters: &[char], typed: &str, finder: &memchr::memmem::Finder<'_>, name: &str, loose: bool) -> Option<i32> {
    // Fast zero-allocation SIMD substring & byte scan for ASCII strings.
    if name.is_ascii() && typed.is_ascii() {
        let h = name.as_bytes();
        let n = typed.as_bytes();
        let word_start = |at: usize| at == 0 || !h[at - 1].is_ascii_alphanumeric();
        if let Some(at) = finder.find(h) {
            let place = if at == 0 { 60 } else if word_start(at) { 30 } else { 0 };
            return Some(100 + place + 10 * n.len() as i32);
        }
        if !loose {
            return None;
        }
        let (mut score, mut wanted, mut previous) = (0, 0, None);
        for (at, &b) in h.iter().enumerate() {
            if b == n[wanted] {
                score += 10;
                if previous == Some(at.wrapping_sub(1)) {
                    score += 15;
                }
                if word_start(at) {
                    score += 10;
                }
                previous = Some(at);
                wanted += 1;
                if wanted == n.len() {
                    return Some(score);
                }
            }
        }
        return None;
    }

    // Non-ASCII fallback: check contiguous substring directly on UTF-8 bytes
    // before falling back to zero-allocation char iteration for loose matching.
    if let Some(byte_at) = finder.find(name.as_bytes()) {
        let word_start = byte_at == 0 || !name[..byte_at].chars().next_back().is_some_and(char::is_alphanumeric);
        let place = if byte_at == 0 { 60 } else if word_start { 30 } else { 0 };
        return Some(100 + place + 10 * letters.len() as i32);
    }
    if !loose {
        return None;
    }
    let (mut score, mut wanted, mut previous, mut prev_char) = (0, 0, None, None::<char>);
    for (at, letter) in name.chars().enumerate() {
        if letter == letters[wanted] {
            score += 10;
            if previous == Some(at.wrapping_sub(1)) {
                score += 15;
            }
            if prev_char.is_none_or(|c| !c.is_alphanumeric()) {
                score += 10;
            }
            previous = Some(at);
            wanted += 1;
            if wanted == letters.len() {
                return Some(score);
            }
        }
        prev_char = Some(letter);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches<'a>(query: &str, names: &[&'a str]) -> Vec<&'a str> {
        let query = Query::parse(query);
        let facts = |name: &'a str| Facts { name, video: name.ends_with(".mp4"), marked: name == "bark.jpg", seen: None, verdict: None, folder: None, size: Some(name.len() as u64 * 1024) };
        // As the search box does: scattered letters only when nothing has
        // them together.
        let pass = |loose: bool| -> Vec<(i32, &'a str)> {
            names.iter().filter_map(|name| Some((query.score(&facts(name), loose)?, *name))).collect()
        };
        let mut scored = pass(false);
        if scored.is_empty() {
            scored = pass(true);
        }
        scored.sort_by_key(|(score, _)| -score);
        scored.into_iter().map(|(_, name)| name).collect()
    }

    const NAMES: &[&str] = &["berserker-bloodmoon.mp4", "bark.jpg", "My-Foo.png", "foo-bar.jpg", "food.webp", "alien.jpg"];

    /// As `matches`, each file a path, its name the last part.
    fn matches_paths<'a>(query: &str, paths: &[&'a str]) -> Vec<&'a str> {
        let query = Query::parse(query);
        let pass = |loose: bool| -> Vec<(i32, &'a str)> {
            paths
                .iter()
                .filter_map(|path| {
                    let name = path.rsplit('/').next().unwrap_or(path);
                    let folder = || std::rc::Rc::from(path.rsplit_once('/').map_or("", |(folder, _)| folder).to_lowercase());
                    let facts = Facts { name, video: false, marked: false, seen: None, verdict: None, folder: Some(&folder), size: None };
                    Some((query.score(&facts, loose)?, *path))
                })
                .collect()
        };
        let mut scored = pass(false);
        if scored.is_empty() {
            scored = pass(true);
        }
        scored.sort_by_key(|(score, _)| -score);
        scored.into_iter().map(|(_, path)| path).collect()
    }

    #[test]
    fn a_folder_matches_too_but_after_a_name() {
        let paths = ["2024/Beach-Trip/img1.jpg", "2024/city/beach.jpg", "2023/misc/sunset.jpg", "2024/city/b-e-a-c-h.png"];
        // In a name first, then in where it is.
        assert_eq!(matches_paths("beach", &paths), ["2024/city/beach.jpg", "2024/Beach-Trip/img1.jpg"]);
        // Across a folder and the name.
        assert_eq!(matches_paths("trip/img", &paths), ["2024/Beach-Trip/img1.jpg"]);
        // Every term must hold, where each can.
        assert_eq!(matches_paths("2024 sunset", &paths), Vec::<&str>::new());
        assert_eq!(matches_paths("2023 sunset", &paths), ["2023/misc/sunset.jpg"]);
        // Letters scattered through a path are no match: they would be in
        // nearly every one; scattered through a name still are.
        let mut scattered = matches_paths("bch", &paths);
        scattered.sort_unstable();
        assert_eq!(scattered, ["2024/city/b-e-a-c-h.png", "2024/city/beach.jpg"]);
    }

    #[test]
    fn letters_match_in_order_and_ignore_case() {
        assert_eq!(matches("brk", NAMES), ["bark.jpg", "berserker-bloodmoon.mp4"]);
        assert_eq!(matches("FOO", NAMES), ["foo-bar.jpg", "food.webp", "My-Foo.png"]);
        assert!(matches("zzz", NAMES).is_empty());
    }

    #[test]
    fn prefix_exclusion_and_several_terms() {
        assert_eq!(matches("^foo", NAMES), ["foo-bar.jpg", "food.webp"]);
        assert_eq!(matches("foo !bar", NAMES), ["food.webp", "My-Foo.png"]);
        assert_eq!(matches("foo .jpg", NAMES), ["foo-bar.jpg"]);
        assert_eq!(matches(".jpg", NAMES).len(), 3);
    }

    #[test]
    fn a_bar_between_sets_of_terms_takes_either() {
        assert_eq!(matches("^food | bark", NAMES), ["bark.jpg", "food.webp"]);
        // Within each side, all its terms hold.
        // Ranked by how well each matches: by name before by kind alone.
        assert_eq!(matches("foo !bar | #video", NAMES), ["food.webp", "My-Foo.png", "berserker-bloodmoon.mp4"]);
        assert_eq!(matches("is:image foo|#video", NAMES).len(), 4);
        // A side not typed yet narrows nothing, and neither does a lone bar.
        assert_eq!(matches("bark |", NAMES), ["bark.jpg"]);
        assert!(Query::parse(" | ").is_empty());
    }

    #[test]
    fn scattered_letters_only_when_nothing_has_them_together() {
        let names = ["barbie-pink.mp4", "t-bare-rabbit-lingerie.mp4", "bark.jpg"];
        assert_eq!(matches("barbie", &names), ["barbie-pink.mp4"]);
        assert_eq!(matches("brbt", &names), ["t-bare-rabbit-lingerie.mp4"]);
    }

    #[test]
    fn kinds_and_sizes() {
        assert_eq!(matches("is:video", NAMES), ["berserker-bloodmoon.mp4"]);
        assert_eq!(matches("#video", NAMES), ["berserker-bloodmoon.mp4"]);
        assert_eq!(matches("#marked", NAMES), ["bark.jpg"]);
        assert!(Query::parse("#vid").is_empty());
        assert_eq!(matches("is:image foo", NAMES).len(), 3);
        assert_eq!(matches("is:marked", NAMES), ["bark.jpg"]);
        // Each name stands for a file of as many kilobytes as it has letters.
        assert_eq!(matches(">20kb", NAMES), ["berserker-bloodmoon.mp4"]);
        assert_eq!(matches("<9KB", NAMES), ["bark.jpg"]);
        assert_eq!(matches(">0.02mb is:video", NAMES), ["berserker-bloodmoon.mp4"]);
        assert!(matches(">1gb", NAMES).is_empty());
        assert_eq!(parse_size("1.5gb"), Some(1_610_612_736));
        assert_eq!(parse_size("10"), Some(10));
        assert_eq!(parse_size("10xb"), None);
    }

    #[test]
    fn an_unfinished_query_matches_everything() {
        assert!(Query::parse("is:vid").is_empty());
        assert!(Query::parse(">").is_empty());
        assert!(Query::parse("  ").is_empty());
        assert!(Query::parse("^").is_empty());
        assert_eq!(matches("", NAMES).len(), NAMES.len());
    }
}
