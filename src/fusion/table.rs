//! The fusion decision table: an ordered list of rules, as data. `class_rule`s say which class a
//! request needs, `pattern_rule`s say how a turn is reviewed. The first rule that matches wins
//! and every decision carries the id of the rule that fired. The table is embedded
//! (`table.toml`); `routing.table` or `~/.config/miso/fusion-table.toml` replaces it. Eco never
//! goes through it. Pure: loading reads one file, evaluating does no I/O.

use super::signals::{Kind, Risk, Scope, Signals};
use super::{Class, Pattern, Tier};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

const EMBEDDED: &str = include_str!("table.toml");
const VERSION: u32 = 1;
/// Names a `lines_min` may refer to.
const THRESHOLDS: [&str; 1] = ["review_min_lines"];
const PLACEHOLDERS: [&str; 7] = ["tier", "lines", "files", "lines_min", "main_class", "answer_chars", "answer_chars_min"];

// ───── the file

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn list(self) -> Vec<String> {
        match self {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawThreshold {
    Num(usize),
    Name(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTable {
    version: u32,
    #[serde(default)]
    class_rule: Vec<RawClassRule>,
    #[serde(default)]
    pattern_rule: Vec<RawPatternRule>,
    #[serde(default)]
    continuity_rule: Vec<super::continuity::RawRule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawClassRule {
    id: String,
    #[serde(default)]
    tiers: Vec<String>,
    #[serde(default)]
    when: RawClassWhen,
    class: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawClassWhen {
    #[serde(default)]
    kind: Vec<String>,
    risk: Option<OneOrMany>,
    scope: Option<OneOrMany>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPatternRule {
    id: String,
    #[serde(default)]
    tiers: Vec<String>,
    #[serde(default)]
    when: RawPatternWhen,
    pattern: String,
    reason: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawPatternWhen {
    wrote: Option<bool>,
    lines_min: Option<RawThreshold>,
    files_min: Option<usize>,
    risk: Option<OneOrMany>,
    review_worth: Option<bool>,
    main_class: Option<OneOrMany>,
    main_class_below: Option<String>,
    answer_only: Option<bool>,
    answer_chars_min: Option<usize>,
}

// ───── the validated table

#[derive(Debug, Clone, PartialEq)]
pub struct ClassRule {
    pub id: String,
    tiers: Vec<Tier>,
    kinds: Vec<Kind>,
    risks: Vec<Risk>,
    scopes: Vec<Scope>,
    pub class: Class,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Threshold {
    Num(usize),
    /// `[routing] review_min_lines`
    ReviewMinLines,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PatternRule {
    pub id: String,
    tiers: Vec<Tier>,
    wrote: Option<bool>,
    lines_min: Option<Threshold>,
    files_min: Option<usize>,
    risks: Vec<Risk>,
    review_worth: Option<bool>,
    main_classes: Vec<Class>,
    main_class_below: Option<Class>,
    answer_only: Option<bool>,
    answer_chars_min: Option<usize>,
    pub pattern: Pattern,
    reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    pub class_rules: Vec<ClassRule>,
    pub pattern_rules: Vec<PatternRule>,
    /// Keep or switch the agent holding the conversation (a table without any uses the embedded ones).
    pub continuity_rules: Vec<super::continuity::Rule>,
}

impl Default for Table {
    fn default() -> Table {
        Table::embedded()
    }
}

/// What a pattern rule looks at.
#[derive(Debug, Clone)]
pub struct PatternCtx {
    pub tier: Tier,
    pub risk: Risk,
    pub main_class: Class,
    pub files: usize,
    pub lines: usize,
    pub review_worth: bool,
    /// `[routing] review_min_lines`.
    pub min_lines: usize,
    /// The turn wrote nothing and its text answer (this many characters) is being considered.
    pub answer_chars: Option<usize>,
}

/// The rule that fired and what it decided.
#[derive(Debug, Clone, PartialEq)]
pub struct PatternHit {
    pub pattern: Pattern,
    pub reason: String,
    pub rule: String,
}

fn many<T>(v: Option<OneOrMany>, what: &str, rule: &str, parse: impl Fn(&str) -> Option<T>, expected: &str) -> Result<Vec<T>, String> {
    v.map(OneOrMany::list)
        .unwrap_or_default()
        .iter()
        .map(|s| parse(s).ok_or_else(|| format!("rule \"{rule}\": unknown {what} \"{s}\" (expected {expected})")))
        .collect()
}

fn tiers(v: &[String], rule: &str) -> Result<Vec<Tier>, String> {
    v.iter()
        .map(|s| match s.parse::<Tier>() {
            Ok(Tier::Eco) => Err(format!("rule \"{rule}\": tier \"eco\" never goes through the table (expected standard | high | max)")),
            Ok(t) => Ok(t),
            Err(_) => Err(format!("rule \"{rule}\": unknown tier \"{s}\" (expected standard | high | max)")),
        })
        .collect()
}

fn check_template(rule: &str, text: &str) -> Result<(), String> {
    let mut rest = text;
    while let Some(i) = rest.find('{') {
        let Some(j) = rest[i..].find('}') else {
            return Err(format!("rule \"{rule}\": reason has an unclosed {{"));
        };
        let name = &rest[i + 1..i + j];
        if !PLACEHOLDERS.contains(&name) {
            return Err(format!("rule \"{rule}\": unknown placeholder {{{name}}} in reason (expected {})", PLACEHOLDERS.join(", ")));
        }
        rest = &rest[i + j + 1..];
    }
    Ok(())
}

impl Table {
    /// The table shipped with Miso.
    pub fn embedded() -> Table {
        Table::parse(EMBEDDED).expect("the embedded fusion table is valid")
    }

    /// Read and validate a table file; every error names the file.
    pub fn load(path: &Path) -> Result<Table, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("fusion table {}: cannot read: {e}", path.display()))?;
        Table::parse(&text).map_err(|e| format!("fusion table {}: {e}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Table, String> {
        let raw: RawTable = toml::from_str(text).map_err(|e| e.to_string().replace('\n', " "))?;
        if raw.version != VERSION {
            return Err(format!("version {} is not supported (this Miso reads version {VERSION})", raw.version));
        }
        let mut t = Table { class_rules: vec![], pattern_rules: vec![], continuity_rules: vec![] };
        let mut seen = HashSet::new();
        for r in raw.class_rule {
            if !seen.insert(r.id.clone()) {
                return Err(format!("duplicate class_rule id \"{}\"", r.id));
            }
            let class: Class = r.class.parse().map_err(|e| format!("rule \"{}\": {e}", r.id))?;
            t.class_rules.push(ClassRule {
                tiers: tiers(&r.tiers, &r.id)?,
                kinds: many(
                    Some(OneOrMany::Many(r.when.kind)),
                    "kind",
                    &r.id,
                    Kind::parse,
                    "question | explain | edit | bugfix | refactor | feature | review | ops",
                )?,
                risks: many(r.when.risk, "risk", &r.id, Risk::parse, "low | high")?,
                scopes: many(r.when.scope, "scope", &r.id, Scope::parse, "small | multi")?,
                class,
                id: r.id,
            });
        }
        let Some(last) = t.class_rules.last() else { return Err("no class_rule: the table needs at least a catch-all".into()) };
        if !last.is_catch_all() {
            return Err(format!("the last class_rule (\"{}\") must be a catch-all: no tiers and no when", last.id));
        }
        let mut seen = HashSet::new();
        for r in raw.pattern_rule {
            if !seen.insert(r.id.clone()) {
                return Err(format!("duplicate pattern_rule id \"{}\"", r.id));
            }
            let pattern: Pattern = r.pattern.parse().map_err(|e| format!("rule \"{}\": {e}", r.id))?;
            let w = r.when;
            let lines_min = match w.lines_min {
                None => None,
                Some(RawThreshold::Num(n)) => Some(Threshold::Num(n)),
                Some(RawThreshold::Name(n)) if n == "review_min_lines" => Some(Threshold::ReviewMinLines),
                Some(RawThreshold::Name(n)) => {
                    return Err(format!("rule \"{}\": unknown threshold \"{n}\" (expected a number or {})", r.id, THRESHOLDS.join(", ")))
                }
            };
            let class_of = |s: &str| s.parse::<Class>().ok();
            let main_class_below = match w.main_class_below {
                None => None,
                Some(c) => Some(c.parse::<Class>().map_err(|e| format!("rule \"{}\": main_class_below: {e}", r.id))?),
            };
            if let Some(text) = &r.reason {
                check_template(&r.id, text)?;
            }
            t.pattern_rules.push(PatternRule {
                tiers: tiers(&r.tiers, &r.id)?,
                wrote: w.wrote,
                lines_min,
                files_min: w.files_min,
                risks: many(w.risk, "risk", &r.id, Risk::parse, "low | high")?,
                review_worth: w.review_worth,
                main_classes: many(w.main_class, "class", &r.id, class_of, "fast | balanced | frontier")?,
                main_class_below,
                answer_only: w.answer_only,
                answer_chars_min: w.answer_chars_min,
                pattern,
                reason: r.reason.unwrap_or_else(|| r.id.clone()),
                id: r.id,
            });
        }
        let Some(last) = t.pattern_rules.last() else { return Err("no pattern_rule: the table needs at least a catch-all".into()) };
        if !last.is_catch_all() {
            return Err(format!("the last pattern_rule (\"{}\") must be a catch-all: no tiers and no when", last.id));
        }
        let mut seen = HashSet::new();
        for r in raw.continuity_rule {
            let r = super::continuity::Rule::parse(r)?;
            if !seen.insert(r.id.clone()) {
                return Err(format!("duplicate continuity_rule id \"{}\"", r.id));
            }
            t.continuity_rules.push(r);
        }
        if t.continuity_rules.is_empty() {
            // an older or minimal table: the shipped continuity rules apply
            t.continuity_rules = Table::embedded().continuity_rules;
        } else if !t.continuity_rules.last().is_some_and(|r| r.is_catch_all()) {
            return Err(format!(
                "the last continuity_rule (\"{}\") must be a catch-all: no when",
                t.continuity_rules.last().map_or("", |r| r.id.as_str())
            ));
        }
        Ok(t)
    }

    /// Keep the agent holding the conversation or switch: the first rule that matches.
    pub fn continuity(&self, c: &super::continuity::Ctx) -> super::continuity::Hit {
        let r = self.continuity_rules.iter().find(|r| r.matches(c)).unwrap_or_else(|| self.continuity_rules.last().expect("a catch-all"));
        r.hit()
    }

    /// The class a request needs at `tier`, and the id of the rule that said so. Eco is read as
    /// standard (it is only ever shown).
    pub fn class(&self, s: &Signals, tier: Tier) -> (Class, &str) {
        let tier = tier.fusion_or_default();
        let r = self.class_rules.iter().find(|r| r.matches(s, tier)).unwrap_or_else(|| self.class_rules.last().expect("a catch-all"));
        (r.class, &r.id)
    }

    /// The characters from which a text answer is worth a review (the first rule that says).
    pub fn answer_chars_min(&self) -> usize {
        self.pattern_rules.iter().find_map(|r| r.answer_chars_min).unwrap_or(200)
    }

    /// How a turn is reviewed. Eco never reviews and is not in the table.
    pub fn pattern(&self, c: &PatternCtx) -> PatternHit {
        if c.tier == Tier::Eco {
            return PatternHit { pattern: Pattern::Single, reason: "eco: no review".into(), rule: "eco".into() };
        }
        let r = self.pattern_rules.iter().find(|r| r.matches(c)).unwrap_or_else(|| self.pattern_rules.last().expect("a catch-all"));
        PatternHit { pattern: r.pattern, reason: r.render(c, self.answer_chars_min()), rule: r.id.clone() }
    }
}

impl ClassRule {
    fn is_catch_all(&self) -> bool {
        self.tiers.is_empty() && self.kinds.is_empty() && self.risks.is_empty() && self.scopes.is_empty()
    }

    fn matches(&self, s: &Signals, tier: Tier) -> bool {
        (self.tiers.is_empty() || self.tiers.contains(&tier))
            && (self.kinds.is_empty() || self.kinds.contains(&s.kind))
            && (self.risks.is_empty() || self.risks.contains(&s.risk))
            && (self.scopes.is_empty() || self.scopes.contains(&s.scope))
    }
}

impl PatternRule {
    fn is_catch_all(&self) -> bool {
        self.tiers.is_empty()
            && self.wrote.is_none()
            && self.lines_min.is_none()
            && self.files_min.is_none()
            && self.risks.is_empty()
            && self.review_worth.is_none()
            && self.main_classes.is_empty()
            && self.main_class_below.is_none()
            && self.answer_only.is_none()
            && self.answer_chars_min.is_none()
    }

    fn lines_from(&self, c: &PatternCtx) -> Option<usize> {
        self.lines_min.map(|t| match t {
            Threshold::Num(n) => n,
            Threshold::ReviewMinLines => c.min_lines,
        })
    }

    fn matches(&self, c: &PatternCtx) -> bool {
        (self.tiers.is_empty() || self.tiers.contains(&c.tier))
            && self.wrote.is_none_or(|w| w == (c.lines > 0 || c.files > 0))
            && self.lines_from(c).is_none_or(|n| c.lines >= n.max(1))
            && self.files_min.is_none_or(|n| c.files >= n)
            && (self.risks.is_empty() || self.risks.contains(&c.risk))
            && self.review_worth.is_none_or(|w| w == c.review_worth)
            && (self.main_classes.is_empty() || self.main_classes.contains(&c.main_class))
            && self.main_class_below.is_none_or(|b| c.main_class < b)
            && self.answer_only.is_none_or(|a| a == c.answer_chars.is_some())
            && self.answer_chars_min.is_none_or(|n| c.answer_chars.is_some_and(|k| k >= n))
    }

    fn render(&self, c: &PatternCtx, answer_min: usize) -> String {
        self.reason
            .replace("{tier}", &c.tier.to_string())
            .replace("{lines}", &c.lines.to_string())
            .replace("{files}", &c.files.to_string())
            .replace("{lines_min}", &self.lines_from(c).unwrap_or(c.min_lines).to_string())
            .replace("{main_class}", &c.main_class.to_string())
            .replace("{answer_chars}", &c.answer_chars.unwrap_or(0).to_string())
            .replace("{answer_chars_min}", &answer_min.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bad(text: &str) -> String {
        Table::parse(text).unwrap_err()
    }

    const OK: &str = "version = 1\n[[class_rule]]\nid = \"c\"\nclass = \"fast\"\n[[pattern_rule]]\nid = \"p\"\npattern = \"single\"\n";

    #[test]
    fn the_embedded_table_loads_and_ends_with_catch_alls() {
        let t = Table::embedded();
        assert!(t.class_rules.last().unwrap().is_catch_all());
        assert!(t.pattern_rules.last().unwrap().is_catch_all());
        assert_eq!(t.answer_chars_min(), super::super::policy::MIN_ANSWER_CHARS);
    }

    #[test]
    fn a_minimal_table_is_valid() {
        let t = Table::parse(OK).unwrap();
        assert_eq!(t.class_rules.len(), 1);
    }

    #[test]
    fn broken_tables_are_refused_with_the_rule_named() {
        assert!(bad(&OK.replace("version = 1", "version = 2")).contains("version 2"));
        assert!(bad(&OK.replace("fast", "huge")).contains("rule \"c\"") && bad(&OK.replace("fast", "huge")).contains("unknown class"));
        assert!(bad(&OK.replace("single", "swarm")).contains("unknown pattern"));
        assert!(bad(&OK.replace("id = \"c\"", "id = \"c\"\ntiers = [\"ultra\"]")).contains("unknown tier \"ultra\""));
        assert!(bad(&OK.replace("id = \"c\"", "id = \"c\"\ntiers = [\"eco\"]")).contains("never goes through"));
        assert!(bad(&OK.replace("id = \"c\"", "id = \"c\"\nwhen = { kind = [\"poetry\"] }")).contains("unknown kind \"poetry\""));
        assert!(bad(&OK.replace("id = \"c\"", "id = \"c\"\nwhen = { risk = \"extreme\" }")).contains("unknown risk"));
        assert!(bad(&OK.replace("id = \"c\"", "id = \"c\"\nwhen = { colour = 1 }")).contains("colour"));
        assert!(bad(&OK.replace("id = \"p\"", "id = \"p\"\nreason = \"{nope}\"")).contains("unknown placeholder {nope}"));
        assert!(
            bad(&OK.replace("pattern = \"single\"", "pattern = \"single\"\nwhen = { lines_min = \"huge\" }")).contains("unknown threshold")
        );
        assert!(bad(&format!("{OK}[[class_rule]]\nid = \"c\"\nclass = \"fast\"\n")).contains("duplicate class_rule id \"c\""));
        assert!(bad(&format!("{OK}[[pattern_rule]]\nid = \"p\"\npattern = \"single\"\n")).contains("duplicate pattern_rule id \"p\""));
        // no catch-all at the end
        assert!(bad(&OK.replace("id = \"c\"", "id = \"c\"\ntiers = [\"high\"]")).contains("catch-all"));
        assert!(bad(&OK.replace("id = \"p\"", "id = \"p\"\nwhen = { wrote = true }")).contains("catch-all"));
        assert!(bad("version = 1\n").contains("no class_rule"));
    }

    #[test]
    fn a_broken_file_names_the_file() {
        let dir = std::env::temp_dir().join(format!("miso-table-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.toml");
        std::fs::write(&f, OK.replace("fast", "huge")).unwrap();
        let e = Table::load(&f).unwrap_err();
        assert!(e.contains("t.toml") && e.contains("rule \"c\""), "{e}");
        assert!(Table::load(&dir.join("missing.toml")).unwrap_err().contains("missing.toml"));
    }

    #[test]
    fn the_first_matching_rule_wins_and_is_named() {
        let t = Table::parse(
            "version = 1\n[[class_rule]]\nid = \"hi\"\nwhen = { risk = \"high\" }\nclass = \"frontier\"\n\
             [[class_rule]]\nid = \"any\"\nclass = \"fast\"\n[[pattern_rule]]\nid = \"p\"\npattern = \"single\"\n",
        )
        .unwrap();
        let s = |risk| Signals { kind: Kind::Edit, scope: Scope::Small, risk, continuation: false, paths: vec![] };
        assert_eq!(t.class(&s(Risk::High), Tier::Standard), (Class::Frontier, "hi"));
        assert_eq!(t.class(&s(Risk::Low), Tier::Max), (Class::Fast, "any"));
    }
}
