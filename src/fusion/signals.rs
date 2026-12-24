//! Signals read from a request, locally and without any LLM: what kind of work it is, how
//! far it reaches, how risky it is. French and English, case-insensitive. Pure functions.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Question,
    Explain,
    Edit,
    Bugfix,
    Refactor,
    Feature,
    Review,
    Ops,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Question => "question",
            Kind::Explain => "explain",
            Kind::Edit => "edit",
            Kind::Bugfix => "bugfix",
            Kind::Refactor => "refactor",
            Kind::Feature => "feature",
            Kind::Review => "review",
            Kind::Ops => "ops",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Small,
    Multi,
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Scope::Small => "small",
            Scope::Multi => "multi",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    Low,
    High,
}

impl fmt::Display for Risk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Risk::Low => "low",
            Risk::High => "high",
        })
    }
}

impl Kind {
    pub const ALL: [Kind; 8] =
        [Kind::Question, Kind::Explain, Kind::Edit, Kind::Bugfix, Kind::Refactor, Kind::Feature, Kind::Review, Kind::Ops];
    /// The kind named by its `Display` text.
    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.to_string() == s.trim())
    }
}

impl Scope {
    pub fn parse(s: &str) -> Option<Scope> {
        [Scope::Small, Scope::Multi].into_iter().find(|k| k.to_string() == s.trim())
    }
}

impl Risk {
    pub fn parse(s: &str) -> Option<Risk> {
        [Risk::Low, Risk::High].into_iter().find(|k| k.to_string() == s.trim())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signals {
    pub kind: Kind,
    pub scope: Scope,
    pub risk: Risk,
    /// A short follow-up ("ok", "continue"): same configuration as the previous message.
    pub continuation: bool,
    /// Distinct file paths the request mentions.
    pub paths: Vec<String>,
}

impl Signals {
    /// One line for the notes and the selector prompt.
    pub fn line(&self) -> String {
        format!(
            "kind={}; scope={}; risk={}; continuation={}; paths={}",
            self.kind,
            self.scope,
            self.risk,
            self.continuation,
            self.paths.len()
        )
    }
}

/// A short follow-up that needs no new routing: same configuration as the previous message.
pub fn is_continuation(msg: &str) -> bool {
    let m: String = msg.trim().trim_end_matches(['.', '!', '…']).to_lowercase();
    const WORDS: [&str; 30] = [
        "continue",
        "go",
        "go on",
        "keep going",
        "ok",
        "okay",
        "yes",
        "y",
        "do it",
        "proceed",
        "next",
        "carry on",
        "sure",
        "yep",
        "oui",
        "ouais",
        "vas-y",
        "vas y",
        "go go",
        "continue stp",
        "fais-le",
        "fais le",
        "ok go",
        "d'accord",
        "dac",
        "parfait",
        "suite",
        "on continue",
        "lance",
        "c'est bon",
    ];
    WORDS.contains(&m.as_str())
}

// A trailing `*` makes a prefix match (`refactor*` = refactor, refactoring…); otherwise the
// term must be a whole word (or phrase).
const BUGFIX: &[&str] = &[
    "bug*",
    "fix",
    "fixes",
    "fixed",
    "fixing",
    "corrige*",
    "error:",
    "erreur*",
    "panic*",
    "stack trace",
    "stacktrace",
    "crash*",
    "failing",
    "échoue*",
    "echoue*",
];
const REFACTOR: &[&str] = &["refactor*", "refacto*", "renomme*", "renam*", "extract*", "découpe*", "decoupe*", "split", "restructur*"];
const FEATURE: &[&str] = &[
    "ajoute*",
    "add",
    "implement*",
    "implémente*",
    "crée*",
    "cree*",
    "create",
    "nouvelle fonctionnalité",
    "nouvelle fonctionnalite",
    "feature*",
];
const REVIEW: &[&str] = &["review*", "relis*", "audit*"];
const OPS: &[&str] = &["deploy*", "déploie*", "ci", "docker*", "release*", "install*", "config*"];
const EXPLAIN: &[&str] = &["explique*", "explain*", "pourquoi", "why", "comment ça marche", "comment ca marche", "how does"];
const EDIT_VERBS: &[&str] = &[
    "change*",
    "modif*",
    "update",
    "updates",
    "remove",
    "supprime*",
    "delete",
    "edit*",
    "write",
    "écris",
    "ecris",
    "replace*",
    "remplace*",
    "move",
    "déplace*",
    "deplace*",
    "met à jour",
    "mets à jour",
];
const QUESTION_START: &[&str] = &["what", "quoi", "est-ce que", "est ce que"];
const WIDE: &[&str] = &[
    "partout",
    "everywhere",
    "all files",
    "tous les fichiers",
    "whole codebase",
    "entire codebase",
    "multi-fichiers",
    "multi-file*",
    "multi fichiers",
];
const RISKY: &[&str] = &[
    "auth",
    "authn",
    "authz",
    "authentication",
    "authentification",
    "authorization",
    "autorisation*",
    "oauth*",
    "password*",
    "mot de passe",
    "mots de passe",
    "token*",
    "secret*",
    "crypto*",
    "migrat*",
    "migrer",
    "schema",
    "schéma",
    "drop table",
    "drop database",
    "delete data",
    "supprime les données",
    "supprime les donnees",
    "rm -rf",
    "concurrenc*",
    "concurrent*",
    "race",
    "races",
    "unsafe",
    "security",
    "sécurité",
    "securite",
    "permission*",
];

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Does `lower` contain one of the terms (see the note on `*` above)?
fn has_any(lower: &str, terms: &[&str]) -> bool {
    terms.iter().any(|t| has_term(lower, t))
}

fn has_term(lower: &str, term: &str) -> bool {
    let (t, prefix) = match term.strip_suffix('*') {
        Some(t) => (t, true),
        None => (term, false),
    };
    lower.match_indices(t).any(|(i, _)| {
        let before = lower[..i].chars().next_back().is_none_or(|c| !is_word(c));
        let after = prefix || lower[i + t.len()..].chars().next().is_none_or(|c| !is_word(c));
        before && after
    })
}

const EXTENSIONS: &[&str] = &[
    "rs", "toml", "md", "py", "js", "ts", "tsx", "jsx", "json", "yaml", "yml", "go", "java", "c", "h", "cpp", "hpp", "css", "html", "sh",
    "sql", "lock", "txt", "rb", "kt", "swift", "cs", "vue", "svelte", "php", "scss", "xml",
];
const ROOTS: &[&str] = &["src", "lib", "tests", "test", "docs", "app", "pkg", "cmd", "crates", "packages", "internal", "scripts"];

fn has_known_ext(seg: &str) -> bool {
    match seg.rsplit_once('.') {
        Some((stem, ext)) => !stem.is_empty() && EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()),
        None => false,
    }
}

fn looks_like_path(tok: &str) -> bool {
    if tok.contains("://") || tok.len() < 2 {
        return false;
    }
    if !tok.contains('/') {
        return has_known_ext(tok);
    }
    let segs: Vec<&str> = tok.split('/').filter(|s| !s.is_empty()).collect();
    let rooted = tok.starts_with("./") || tok.starts_with("../") || tok.starts_with('/') || tok.starts_with("~/");
    rooted && !segs.is_empty()
        || segs.iter().any(|s| has_known_ext(s))
        || tok.ends_with('/') && !segs.is_empty()
        || segs.len() >= 2 && ROOTS.contains(&segs[0])
}

/// Distinct file paths mentioned in `text`, in order of appearance.
pub fn extract_paths(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for raw in text.split_whitespace() {
        let tok = raw.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '<' | '>'));
        let tok = tok.trim_end_matches(['.', ':', '!', '?']);
        // drop a `:12` or `:12:5` position
        let mut tok = tok;
        while let Some((head, tail)) = tok.rsplit_once(':') {
            if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
                tok = head;
            } else {
                break;
            }
        }
        if looks_like_path(tok) && !out.iter().any(|p| p == tok) {
            out.push(tok.to_string());
        }
    }
    out
}

fn kind_of(request: &str, lower: &str) -> Kind {
    let rules: [(&[&str], Kind); 5] =
        [(BUGFIX, Kind::Bugfix), (REFACTOR, Kind::Refactor), (FEATURE, Kind::Feature), (REVIEW, Kind::Review), (OPS, Kind::Ops)];
    for (terms, kind) in rules {
        if has_any(lower, terms) {
            return kind;
        }
    }
    if has_any(lower, EXPLAIN) {
        return Kind::Explain;
    }
    let t = lower.trim();
    let asks = request.trim_end().ends_with('?') || QUESTION_START.iter().any(|s| t.starts_with(s) && has_term(t, s));
    if asks && !has_any(lower, EDIT_VERBS) {
        return Kind::Question;
    }
    Kind::Edit
}

/// Read the signals of a request. `recent_changed_files` = files changed by the previous turn.
pub fn signals(request: &str, recent_changed_files: usize) -> Signals {
    let lower = request.to_lowercase();
    let paths = extract_paths(request);
    let multi = paths.len() >= 3 || has_any(&lower, WIDE) || recent_changed_files >= 5;
    let risky = has_any(&lower, RISKY) || has_word_exact(request, "DROP");
    Signals {
        kind: kind_of(request, &lower),
        scope: if multi { Scope::Multi } else { Scope::Small },
        risk: if risky { Risk::High } else { Risk::Low },
        continuation: is_continuation(request),
        paths,
    }
}

/// Words that make a short request lean on what was said before it.
const REFERENCES: &[&str] = &[
    "pareil",
    "de même",
    "idem",
    "le reste",
    "la suite",
    "les autres",
    "l'autre",
    "aussi",
    "également",
    "ça",
    "ca",
    "cela",
    "celui-là",
    "celle-là",
    "ceux-là",
    "le même",
    "la même",
    "same",
    "the rest",
    "the others",
    "the other",
    "also",
    "too",
    "it",
    "that",
    "this",
    "them",
    "those",
];

/// A short request that only makes sense with the previous one ("go", "fix it", "pareil pour le
/// reste"). One that names a file, or only asks a question, stands on its own.
fn leans_on_previous(request: &str, s: &Signals) -> bool {
    s.continuation
        || (request.chars().count() < 120
            && s.paths.is_empty()
            && !matches!(s.kind, Kind::Question | Kind::Explain)
            && has_any(&request.to_lowercase().replace('’', "'"), REFERENCES))
}

/// [`signals`], for a request that follows `before` (oldest first): a follow-up is as risky as the
/// request it leans on. Raises the risk, never lowers it.
pub fn signals_after(request: &str, recent_changed_files: usize, before: &[super::Exchange]) -> Signals {
    let mut s = signals(request, recent_changed_files);
    if !leans_on_previous(request, &s) {
        return s;
    }
    // (a message without words, a picture alone, brings no subject of its own)
    for e in before.iter().rev().filter(|e| !e.user.trim().is_empty()) {
        let past = signals(&e.user, 0);
        s.risk = s.risk.max(past.risk);
        if !leans_on_previous(&e.user, &past) {
            break;
        }
    }
    s
}

/// Case-sensitive whole word (the SQL keyword `DROP` must not match "drop the idea").
fn has_word_exact(text: &str, word: &str) -> bool {
    text.split(|c: char| !is_word(c)).any(|w| w == word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_follow_up_is_as_risky_as_what_it_leans_on() {
        let after = |r: &str, before: &[&str]| {
            let b: Vec<_> = before.iter().map(|u| crate::fusion::Exchange { user: u.to_string(), ..Default::default() }).collect();
            signals_after(r, 0, &b).risk
        };
        const AUTH: &str = "refactor the auth middleware";
        assert_eq!(sig(AUTH).risk, Risk::High);
        for r in ["go", "oui", "fix it", "corrige ça", "pareil pour le reste", "fais aussi les tests"] {
            assert_eq!(after(r, &[AUTH]), Risk::High, "{r}");
            assert_eq!(after(r, &[AUTH, "ok"]), Risk::High, "{r}: through another follow-up");
            assert_eq!(after(r, &[AUTH, "rename the button"]), Risk::Low, "{r}: a new subject came between");
            assert_eq!(after(r, &[]), Risk::Low, "{r}");
        }
        // stands on its own: a subject, a file, a question, a long request
        for r in ["rename the button", "merci", "fix it in src/ui.rs", "c'est quoi ça ?"] {
            assert_eq!(after(r, &[AUTH]), Risk::Low, "{r}");
        }
        assert_eq!(after(&format!("write it {}", "word ".repeat(30)), &[AUTH]), Risk::Low);
    }

    fn sig(r: &str) -> Signals {
        signals(r, 0)
    }

    #[test]
    fn kind_table() {
        let table: &[(&str, Kind)] = &[
            ("there is a bug in the parser", Kind::Bugfix),
            ("fix the login page", Kind::Bugfix),
            ("corrige le calcul de la remise", Kind::Bugfix),
            ("error: cannot find value `x` in this scope", Kind::Bugfix),
            ("thread 'main' panicked at src/lib.rs:3", Kind::Bugfix),
            ("voici la stack trace de l'appli", Kind::Bugfix),
            ("the server crashes at startup", Kind::Bugfix),
            ("the test is failing on CI", Kind::Bugfix),
            ("le test échoue depuis hier", Kind::Bugfix),
            ("une erreur apparait au démarrage", Kind::Bugfix),
            ("refactor the parser module", Kind::Refactor),
            ("refacto du module de paiement", Kind::Refactor),
            ("renomme la fonction foo en bar", Kind::Refactor),
            ("rename this variable", Kind::Refactor),
            ("extract a helper from main", Kind::Refactor),
            ("découpe ce fichier en deux", Kind::Refactor),
            ("split the handler in two", Kind::Refactor),
            ("restructure the config loading", Kind::Refactor),
            ("ajoute une commande export", Kind::Feature),
            ("add a retry option", Kind::Feature),
            ("implement the cache layer", Kind::Feature),
            ("implémente le tri stable", Kind::Feature),
            ("crée un nouvel endpoint", Kind::Feature),
            ("create a settings page", Kind::Feature),
            ("nouvelle fonctionnalité: export csv", Kind::Feature),
            ("new feature request for exports", Kind::Feature),
            ("review my diff", Kind::Review),
            ("relis ce fichier", Kind::Review),
            ("audit the dependencies", Kind::Review),
            ("deploy to staging", Kind::Ops),
            ("the ci is red", Kind::Ops),
            ("update the dockerfile for docker", Kind::Ops),
            ("prepare the release notes", Kind::Ops),
            ("install the toolchain", Kind::Ops),
            ("the config is wrong", Kind::Ops),
            ("explique ce module", Kind::Explain),
            ("explain this function", Kind::Explain),
            ("pourquoi ce test est lent", Kind::Explain),
            ("why is it slow", Kind::Explain),
            ("comment ça marche le routage", Kind::Explain),
            ("how does the selector work", Kind::Explain),
            ("is this thread safe?", Kind::Question),
            ("what is the default timeout", Kind::Question),
            ("quoi de neuf dans ce commit", Kind::Question),
            ("est-ce que ça compile", Kind::Question),
            ("can you change the color?", Kind::Edit),
            ("what about renaming it", Kind::Refactor),
            ("update the readme", Kind::Edit),
            ("remove the unused import", Kind::Edit),
            ("hello", Kind::Edit),
            ("", Kind::Edit),
        ];
        for (r, k) in table {
            assert_eq!(sig(r).kind, *k, "{r:?}");
        }
    }

    #[test]
    fn priority_order_when_several_match() {
        assert_eq!(sig("fix and refactor the parser").kind, Kind::Bugfix);
        assert_eq!(sig("refactor and add a test").kind, Kind::Refactor);
        assert_eq!(sig("add a feature and review it").kind, Kind::Feature);
        assert_eq!(sig("review the docker setup").kind, Kind::Review);
        assert_eq!(sig("deploy and explain why").kind, Kind::Ops);
        assert_eq!(sig("explain why it is slow?").kind, Kind::Explain);
    }

    #[test]
    fn words_match_as_words_not_substrings() {
        assert_eq!(sig("address the comment").kind, Kind::Edit, "add is not address");
        assert_eq!(sig("the ancient circuit").kind, Kind::Edit, "ci is not circuit");
        assert_eq!(sig("update the fixture").kind, Kind::Edit, "fix is not fixture");
        assert_eq!(sig("debug this").kind, Kind::Edit);
        assert_eq!(sig("the author said so").risk, Risk::Low, "auth is not author");
    }

    #[test]
    fn scope_table() {
        let table: &[(&str, usize, Scope)] = &[
            ("fix the parser", 0, Scope::Small),
            ("change src/a.rs and src/b.rs", 0, Scope::Small),
            ("change src/a.rs, src/b.rs and src/c.rs", 0, Scope::Multi),
            ("same file src/a.rs src/a.rs src/a.rs", 0, Scope::Small),
            ("rename it partout", 0, Scope::Multi),
            ("update this everywhere", 0, Scope::Multi),
            ("touch all files", 0, Scope::Multi),
            ("modifie tous les fichiers", 0, Scope::Multi),
            ("scan the whole codebase", 0, Scope::Multi),
            ("un changement multi-fichiers", 0, Scope::Multi),
            ("fix it", 4, Scope::Small),
            ("fix it", 5, Scope::Multi),
            ("fix it", 12, Scope::Multi),
        ];
        for (r, n, s) in table {
            assert_eq!(signals(r, *n).scope, *s, "{r:?} {n}");
        }
    }

    #[test]
    fn risk_table() {
        let high = [
            "fix the auth middleware",
            "rotate the secret",
            "stocke le mot de passe",
            "check the password hash",
            "the token expires",
            "use a better crypto library",
            "write a migration",
            "migrate the db",
            "change the schema",
            "run DROP TABLE users",
            "delete data older than a year",
            "supprime les données du client",
            "clean with rm -rf build",
            "a bug under concurrency",
            "problème de concurrence",
            "there is a race here",
            "remove this unsafe block",
            "improve security",
            "revue de sécurité",
            "fix the permission check",
        ];
        for r in high {
            assert_eq!(sig(r).risk, Risk::High, "{r:?}");
        }
        let low = ["rename a variable", "drop the idea", "explain the parser", "the track is racing", "update the readme"];
        for r in low {
            assert_eq!(sig(r).risk, Risk::Low, "{r:?}");
        }
    }

    #[test]
    fn continuation_reuses_the_existing_detector() {
        assert!(sig("OK.").continuation && sig("vas-y").continuation && sig("continue").continuation);
        assert!(!sig("continue with the refund test").continuation);
    }

    #[test]
    fn paths_are_extracted_and_deduplicated() {
        let p = extract_paths("look at `src/main.rs:12:3`, (Cargo.toml) and src/main.rs then ./run.sh, https://x.io/a.rs and/or docs/");
        assert_eq!(p, ["src/main.rs", "Cargo.toml", "./run.sh", "docs/"]);
        assert!(extract_paths("no path here, v1.2 and e.g. this").is_empty());
        assert_eq!(extract_paths("edit src/lib/util").len(), 1);
    }

    #[test]
    fn line_summarises_the_signals() {
        let s = signals("fix src/a.rs src/b.rs src/c.rs", 0);
        assert_eq!(s.line(), "kind=bugfix; scope=multi; risk=low; continuation=false; paths=3");
    }
}
