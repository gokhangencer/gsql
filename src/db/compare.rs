//! Compares the structures of two databases, which may be of different engines.
//!
//! Between engines, types and defaults are compared by what they mean. What has no exact counterpart counts as
//! approximately the same, and sources are only checked for existence.

use std::{collections::HashMap, time::Duration};

use similar::{DiffOp, TextDiff};

use super::{
    catalog::ObjectKind,
    engine::Engine,
    structure::{Column, Content, ForeignKey, Index, IndexKind, Object, Rule, Structure, Table},
    sync::translated,
};

const DIFF_TIME: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Different,
    OnlyLeft,
    OnlyRight,
    /// On both sides, but there is no way to compare the contents.
    NotCompared,
    Same,
}

/// An object that is on one side or on both. The numbers are positions in the structures.
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub left: Option<usize>,
    pub right: Option<usize>,
    pub status: Status,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Verdict {
    #[default]
    Same,
    /// As close as the other engine gets, which is not a difference.
    Approximate,
    Different,
    OnlyLeft,
    OnlyRight,
}

impl Verdict {
    pub fn is_difference(self) -> bool {
        matches!(self, Verdict::Different | Verdict::OnlyLeft | Verdict::OnlyRight)
    }

    fn of(same: bool) -> Self {
        if same { Verdict::Same } else { Verdict::Different }
    }

    fn worse(self, other: Self) -> Self {
        let rank = |v| match v {
            Verdict::Same => 0,
            Verdict::Approximate => 1,
            _ => 2,
        };
        if rank(other) > rank(self) { other } else { self }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cell {
    pub text: String,
    pub verdict: Verdict,
}

/// A line of the side-by-side view: a column, an index and so on, or a line of a source.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub section: Section,
    pub verdict: Verdict,
    /// Empty where that side has no counterpart.
    pub left: Vec<Cell>,
    pub right: Vec<Cell>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Columns,
    Indexes,
    ForeignKeys,
    Checks,
    Triggers,
    Source,
}

pub struct Comparison {
    pub left: Structure,
    pub right: Structure,
    pub pairs: Vec<Pair>,
}

/// How the two sides are compared.
#[derive(Clone, Copy)]
pub(super) struct Rules<'a> {
    pub left: Engine,
    pub right: Engine,
    /// Schemas whose names mean the same and are left out of sources.
    pub schemas: Option<(&'a str, &'a str)>,
}

impl Rules<'_> {
    fn crosses(self) -> bool {
        self.left != self.right
    }

    /// Whether names differ by more than upper and lower case.
    fn ignores_case(self) -> bool {
        self.crosses() || matches!(self.left, Engine::SqlServer | Engine::MySql)
    }

    fn name(self, name: &str) -> String {
        if self.ignores_case() { name.to_lowercase() } else { name.to_string() }
    }

    pub fn same_name(self, a: &str, b: &str) -> bool {
        a == b || self.ignores_case() && a.to_lowercase() == b.to_lowercase()
    }

    pub fn same_names<'b>(self, a: impl IntoIterator<Item = &'b String>, b: impl IntoIterator<Item = &'b String>) -> bool {
        a.into_iter().map(|n| self.name(n)).eq(b.into_iter().map(|n| self.name(n)))
    }
}

pub(super) fn default_schema(engine: Engine) -> &'static str {
    match engine {
        Engine::SqlServer => "dbo",
        Engine::Postgres => "public",
        _ => "",
    }
}

type Keys<'a, T> = &'a dyn Fn(&T) -> Option<String>;

/// Pairs equal keys. Every pass, with the keys of the left and of the right side, only looks at what is left over.
/// What has no counterpart comes at the end, in its order.
fn pair<T>(left: &[T], right: &[T], passes: &[(Keys<T>, Keys<T>)]) -> Vec<(Option<usize>, Option<usize>)> {
    let mut partner: Vec<Option<usize>> = vec![None; left.len()];
    let mut taken = vec![false; right.len()];
    for (left_key, right_key) in passes {
        let mut by_key: HashMap<String, Vec<usize>> = HashMap::new();
        for ix in (0..right.len()).rev().filter(|ix| !taken[*ix]) {
            if let Some(key) = right_key(&right[ix]) {
                by_key.entry(key).or_default().push(ix);
            }
        }
        for ix in 0..left.len() {
            if partner[ix].is_none()
                && let Some(key) = left_key(&left[ix])
                && let Some(other) = by_key.get_mut(&key).and_then(Vec::pop)
            {
                partner[ix] = Some(other);
                taken[other] = true;
            }
        }
    }
    let mut pairs: Vec<_> = partner.into_iter().enumerate().map(|(ix, other)| (Some(ix), other)).collect();
    pairs.extend((0..right.len()).filter(|ix| !taken[*ix]).map(|ix| (None, Some(ix))));
    pairs
}

impl Comparison {
    pub fn new(mut left: Structure, mut right: Structure) -> Self {
        if left.engine != right.engine {
            // Routines of the same name differ by types, which have other names on the other side.
            for side in [&mut left, &mut right] {
                for o in side.objects.iter_mut().filter(|o| o.kind != ObjectKind::Table) {
                    if let Some(at) = o.name.find('(').filter(|_| side.engine == Engine::Postgres) {
                        o.name.truncate(at);
                    }
                }
                side.objects.dedup_by(|a, b| (a.kind, &a.schema, &a.name) == (b.kind, &b.schema, &b.name));
            }
        }
        let mut this = Self { left, right, pairs: Vec::new() };
        let rules = this.rules();
        let key = |schema: &str, o: &Object| Some(format!("{:?}\0{}\0{}", o.kind, rules.name(schema), rules.name(&o.name)));
        let (left, right) = (&this.left, &this.right);
        let found = if left.schema.is_none() && right.schema.is_none() {
            let schema = |engine: Engine, o: &Object| {
                if rules.crosses() && o.schema == default_schema(engine) { String::new() } else { o.schema.clone() }
            };
            let keys: (Keys<Object>, Keys<Object>) =
                (&|o| key(&schema(left.engine, o), o), &|o| key(&schema(right.engine, o), o));
            pair(&left.objects, &right.objects, &[keys])
        } else {
            // The side with all schemas prefers the one that is called like the other side, then the usual one.
            let named = |side: &Structure, name: &str, o: &Object| {
                (side.schema.is_some() || rules.same_name(&o.schema, name)).then(|| key("", o)).flatten()
            };
            let (l, r) = (left.schema.as_deref().unwrap_or_default(), right.schema.as_deref().unwrap_or_default());
            let same: (Keys<Object>, Keys<Object>) = (&|o| named(left, r, o), &|o| named(right, l, o));
            let usual: (Keys<Object>, Keys<Object>) = (
                &|o| named(left, default_schema(left.engine), o),
                &|o| named(right, default_schema(right.engine), o),
            );
            pair(&left.objects, &right.objects, &[same, usual, (&|o| key("", o), &|o| key("", o))])
        };
        let mut pairs: Vec<Pair> = found
            .into_iter()
            .map(|(l, r)| {
                let status = match (l, r) {
                    (Some(l), Some(r)) => status(rules, &left.objects[l].content, &right.objects[r].content),
                    (Some(_), None) => Status::OnlyLeft,
                    _ => Status::OnlyRight,
                };
                Pair { left: l, right: r, status }
            })
            .collect();
        pairs.sort_by_cached_key(|p| {
            let o = this.object(p);
            (kind_order(o.kind), o.schema.to_lowercase(), o.name.to_lowercase())
        });
        this.pairs = pairs;
        this
    }

    fn rules(&self) -> Rules<'_> {
        let schemas = self.left.schema.as_deref().zip(self.right.schema.as_deref());
        Rules { left: self.left.engine, right: self.right.engine, schemas }
    }

    /// The object on the side that has it.
    pub fn object(&self, pair: &Pair) -> &Object {
        match (pair.left, pair.right) {
            (Some(ix), _) => &self.left.objects[ix],
            (None, Some(ix)) => &self.right.objects[ix],
            (None, None) => unreachable!("a pair has a side"),
        }
    }

    /// The contents of a pair side by side.
    pub fn lines(&self, pair: &Pair) -> Vec<Line> {
        let left = pair.left.map(|ix| &self.left.objects[ix].content);
        let right = pair.right.map(|ix| &self.right.objects[ix].content);
        if let Some(Content::Table(_)) = left.or(right) {
            let table = |side: Option<&Content>| match side {
                Some(Content::Table(table)) => table.clone(),
                _ => Table::default(),
            };
            return table_lines(self.rules(), &table(left), &table(right));
        }
        let source = |side: Option<&Content>| match side {
            Some(Content::Source(Some(source))) => source.clone(),
            Some(_) => "-- The definition is encrypted or not visible to you.".into(),
            None => String::new(),
        };
        source_lines(self.rules(), &source(left), &source(right), pair.status != Status::NotCompared)
    }
}

fn kind_order(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Table => 0,
        ObjectKind::View => 1,
        ObjectKind::Procedure => 2,
        ObjectKind::ScalarFunction | ObjectKind::TableFunction => 3,
        ObjectKind::Package => 4,
        ObjectKind::Synonym => 5,
        ObjectKind::Sequence => 6,
        ObjectKind::Type => 7,
    }
}

fn status(rules: Rules, left: &Content, right: &Content) -> Status {
    let same = match (left, right) {
        (Content::Table(l), Content::Table(r)) => !table_lines(rules, l, r).iter().any(|line| line.verdict.is_difference()),
        (Content::Source(Some(l)), Content::Source(Some(r))) if !rules.crosses() => same_source(rules, l, r),
        _ => return Status::NotCompared,
    };
    if same { Status::Same } else { Status::Different }
}

fn line(section: Section, left: Vec<Cell>, right: Vec<Cell>) -> Line {
    let verdict = match (left.is_empty(), right.is_empty()) {
        (false, true) => Verdict::OnlyLeft,
        (true, false) => Verdict::OnlyRight,
        _ => left.iter().fold(Verdict::Same, |worst, cell| worst.worse(cell.verdict)),
    };
    Line { section, verdict, left, right }
}

/// Lines of two lists whose members have been paired. `cells` writes a member and `judge` compares two, cell by cell.
fn lines<T>(
    section: Section,
    left: &[T],
    right: &[T],
    pairs: Vec<(Option<usize>, Option<usize>)>,
    cells: impl Fn(&T, bool) -> Vec<String>,
    judge: impl Fn(&T, &T) -> Vec<Verdict>,
) -> Vec<Line> {
    let make = |(l, r): (Option<usize>, Option<usize>)| {
        let (l, r) = (l.map(|ix| &left[ix]), r.map(|ix| &right[ix]));
        let verdicts = l.zip(r).map(|(l, r)| judge(l, r)).unwrap_or_default();
        let side = |member: Option<&T>, is_left: bool| -> Vec<Cell> {
            let texts = member.map(|m| cells(m, is_left)).unwrap_or_default();
            let verdict = |ix| verdicts.get(ix).copied().unwrap_or_default();
            texts.into_iter().enumerate().map(|(ix, text)| Cell { text, verdict: verdict(ix) }).collect()
        };
        line(section, side(l, true), side(r, false))
    };
    pairs.into_iter().map(make).collect()
}

type Pairs = Vec<(Option<usize>, Option<usize>)>;

pub(super) fn pair_columns(rules: Rules, left: &[Column], right: &[Column]) -> Pairs {
    let name = |c: &Column| Some(rules.name(&c.name));
    pair(left, right, &[(&name, &name)])
}

/// Names of constraints are often made up by the server, so what they do comes first, here and below.
pub(super) fn pair_indexes(rules: Rules, left: &[Index], right: &[Index]) -> Pairs {
    let shape = |i: &Index| {
        let columns: Vec<_> = i.columns.iter().map(|(name, down)| (rules.name(name), *down)).collect();
        Some(format!("{:?}{columns:?}", if rules.crosses() { index_group(i.kind) } else { i.kind }))
    };
    let name = |i: &Index| Some(if i.kind == IndexKind::Primary { "\0".into() } else { rules.name(&i.name) });
    pair(left, right, &[(&shape, &shape), (&name, &name)])
}

pub(super) fn pair_foreign_keys(rules: Rules, left: &[ForeignKey], right: &[ForeignKey]) -> Pairs {
    let target = |k: &ForeignKey| {
        Some(format!("{:?}{}{:?}", names(rules, &k.columns), rules.name(&k.table), names(rules, &k.referenced)))
    };
    let name = |k: &ForeignKey| Some(rules.name(&k.name));
    pair(left, right, &[(&target, &target), (&name, &name)])
}

pub(super) fn pair_checks(rules: Rules, left: &[Rule], right: &[Rule]) -> Pairs {
    let source = |r: &Rule| Some(squeeze(&r.source));
    let name = |r: &Rule| Some(rules.name(&r.name));
    pair(left, right, &[(&source, &source), (&name, &name)])
}

pub(super) fn pair_triggers(rules: Rules, left: &[Rule], right: &[Rule]) -> Pairs {
    let name = |r: &Rule| Some(rules.name(&r.name));
    pair(left, right, &[(&name, &name)])
}

fn table_lines(rules: Rules, left: &Table, right: &Table) -> Vec<Line> {
    let crosses = rules.crosses();
    let mut out = lines(
        Section::Columns,
        &left.columns,
        &right.columns,
        pair_columns(rules, &left.columns, &right.columns),
        |c, _| column_cells(c),
        |l, r| judge_columns(rules, l, r),
    );

    let pairs = pair_indexes(rules, &left.indexes, &right.indexes);
    let mut indexes = lines(
        Section::Indexes,
        &left.indexes,
        &right.indexes,
        pairs.clone(),
        |i, _| index_cells(i),
        |l, r| judge_indexes(rules, l, r),
    );
    if crosses {
        // MySQL adds an index for every foreign key by itself.
        for (line, (l, r)) in indexes.iter_mut().zip(pairs) {
            let (index, table, engine) = match (l, r) {
                (Some(ix), None) => (&left.indexes[ix], left, rules.left),
                (None, Some(ix)) => (&right.indexes[ix], right, rules.right),
                _ => continue,
            };
            let columns = || index.columns.iter().map(|(name, _)| name);
            let is_for_key = table.foreign_keys.iter().any(|k| rules.same_names(columns(), &k.columns));
            if engine == Engine::MySql && index.kind == IndexKind::Index && is_for_key {
                line.verdict = Verdict::Approximate;
            }
        }
    }
    out.extend(indexes);

    out.extend(lines(
        Section::ForeignKeys,
        &left.foreign_keys,
        &right.foreign_keys,
        pair_foreign_keys(rules, &left.foreign_keys, &right.foreign_keys),
        |k, _| foreign_key_cells(k),
        |l, r| judge_foreign_keys(rules, l, r),
    ));

    if crosses {
        // Conditions are written in the language of their server.
        let all = |rules: &[Rule]| -> Vec<Vec<Cell>> {
            rules.iter().map(|r| vec![cell(&r.name), cell(&r.source)]).collect()
        };
        for (l, r) in [(all(&left.checks), true), (all(&right.checks), false)].into_iter().flat_map(|(all, is_left)| {
            all.into_iter().map(move |cells| if is_left { (cells, Vec::new()) } else { (Vec::new(), cells) })
        }) {
            out.push(Line { verdict: Verdict::Approximate, ..line(Section::Checks, l, r) });
        }
    } else {
        out.extend(lines(
            Section::Checks,
            &left.checks,
            &right.checks,
            pair_checks(rules, &left.checks, &right.checks),
            |r, _| vec![r.name.clone(), r.source.clone()],
            |l, r| vec![Verdict::Same, Verdict::of(squeeze(&l.source) == squeeze(&r.source))],
        ));
    }

    for (l, r) in pair_triggers(rules, &left.triggers, &right.triggers) {
        let (l, r) = (l.map(|ix| &left.triggers[ix]), r.map(|ix| &right.triggers[ix]));
        let head = |t: Option<&Rule>| t.map(|t| vec![cell(&t.name)]).unwrap_or_default();
        let mut head = line(Section::Triggers, head(l), head(r));
        let Some((l, r)) = l.zip(r) else {
            out.push(head);
            continue;
        };
        if crosses {
            head.verdict = Verdict::Approximate;
        } else if !same_source(rules, &l.source, &r.source) {
            head.verdict = Verdict::Different;
            out.push(head);
            let changed = source_lines(rules, &l.source, &r.source, true);
            out.extend(changed.into_iter().map(|line| Line { section: Section::Triggers, ..line }));
            continue;
        }
        out.push(head);
    }
    out
}

fn cell(text: &str) -> Cell {
    Cell { text: text.into(), verdict: Verdict::Same }
}

fn names(rules: Rules, all: &[String]) -> Vec<String> {
    all.iter().map(|n| rules.name(n)).collect()
}

fn column_cells(c: &Column) -> Vec<String> {
    let value = match c {
        _ if !c.computed.is_empty() => format!("AS {}", c.computed),
        _ if c.automatic => "IDENTITY".into(),
        _ if !c.default.is_empty() => format!("DEFAULT {}", c.default),
        _ => String::new(),
    };
    vec![c.name.clone(), c.ty.clone(), if c.nullable { "NULL" } else { "NOT NULL" }.into(), value, c.extra.clone()]
}

pub(super) fn judge_columns(rules: Rules, l: &Column, r: &Column) -> Vec<Verdict> {
    let (is_computed, was_computed) = (!l.computed.is_empty(), !r.computed.is_empty());
    let ty = if !rules.crosses() {
        Verdict::of(plain_type(&l.ty) == plain_type(&r.ty))
    } else if is_computed && was_computed {
        compare_types(rules, &l.ty, &r.ty).min_approximate()
    } else {
        compare_types(rules, &l.ty, &r.ty)
    };
    let value = if is_computed != was_computed || l.automatic != r.automatic {
        Verdict::Different
    } else if is_computed {
        match squeeze(&l.computed) == squeeze(&r.computed) {
            true => Verdict::Same,
            false if rules.crosses() => Verdict::Approximate,
            false => Verdict::Different,
        }
    } else {
        compare_defaults(rules, &l.default, &r.default)
    };
    let extra = Verdict::of(rules.crosses() || l.extra.eq_ignore_ascii_case(&r.extra));
    vec![Verdict::Same, ty, Verdict::of(l.nullable == r.nullable), value, extra]
}

impl Verdict {
    /// For what the server works out by itself, so that it cannot be wrong.
    fn min_approximate(self) -> Self {
        if self.is_difference() { Verdict::Approximate } else { self }
    }
}

/// A constraint and an index that is unique do the same.
fn index_group(kind: IndexKind) -> IndexKind {
    if kind == IndexKind::UniqueConstraint { IndexKind::UniqueIndex } else { kind }
}

fn index_cells(i: &Index) -> Vec<String> {
    let kind = match i.kind {
        IndexKind::Primary => "PRIMARY KEY",
        IndexKind::UniqueConstraint => "UNIQUE",
        IndexKind::UniqueIndex => "UNIQUE INDEX",
        IndexKind::Index => "INDEX",
    };
    let columns: Vec<_> = i.columns.iter().map(|(name, down)| format!("{name}{}", if *down { " DESC" } else { "" })).collect();
    vec![
        i.name.clone(),
        kind.into(),
        format!("({})", columns.join(", ")),
        if i.included.is_empty() { String::new() } else { format!("INCLUDE ({})", i.included.join(", ")) },
        if i.filter.is_empty() { String::new() } else { format!("WHERE {}", i.filter) },
        i.extra.clone(),
    ]
}

pub(super) fn judge_indexes(rules: Rules, l: &Index, r: &Index) -> Vec<Verdict> {
    let crosses = rules.crosses();
    let kind = if crosses { index_group(l.kind) == index_group(r.kind) } else { l.kind == r.kind };
    let columns = l.columns.iter().map(|c| c.1).eq(r.columns.iter().map(|c| c.1))
        && rules.same_names(l.columns.iter().map(|c| &c.0), r.columns.iter().map(|c| &c.0));
    let sorted = |all: &[String]| {
        let mut all = names(rules, all);
        all.sort_unstable();
        all
    };
    let filter = match squeeze(&l.filter) == squeeze(&r.filter) {
        true => Verdict::Same,
        false if crosses && !l.filter.is_empty() && !r.filter.is_empty() => Verdict::Approximate,
        false => Verdict::Different,
    };
    let included = match sorted(&l.included) == sorted(&r.included) {
        true => Verdict::Same,
        // Only some engines have them, and they only make reading faster.
        false if crosses => Verdict::Approximate,
        false => Verdict::Different,
    };
    vec![Verdict::Same, Verdict::of(kind), Verdict::of(columns), included, filter, Verdict::of(crosses || l.extra == r.extra)]
}

fn foreign_key_cells(k: &ForeignKey) -> Vec<String> {
    let schema = if k.schema.is_empty() { String::new() } else { format!("{}.", k.schema) };
    let action = |event: &str, action: &str| match action {
        "" | "NO ACTION" => String::new(),
        _ => format!("ON {event} {action}"),
    };
    vec![
        k.name.clone(),
        format!("({})", k.columns.join(", ")),
        format!("→ {schema}{} ({})", k.table, k.referenced.join(", ")),
        action("DELETE", &k.on_delete),
        action("UPDATE", &k.on_update),
    ]
}

pub(super) fn judge_foreign_keys(rules: Rules, l: &ForeignKey, r: &ForeignKey) -> Vec<Verdict> {
    let target = rules.same_name(&l.table, &r.table)
        && rules.same_names(&l.referenced, &r.referenced)
        && (rules.crosses() || rules.same_name(&l.schema, &r.schema));
    // Both keep the row from being deleted.
    let action = |action: &str| match action {
        "" | "RESTRICT" => "NO ACTION".to_string(),
        other => other.to_string(),
    };
    let on_update = match action(&l.on_update) == action(&r.on_update) {
        true => Verdict::Same,
        // Oracle has no such rule.
        false if rules.crosses() && [rules.left, rules.right].contains(&Engine::Oracle) => Verdict::Approximate,
        false => Verdict::Different,
    };
    vec![
        Verdict::Same,
        Verdict::of(rules.same_names(&l.columns, &r.columns)),
        Verdict::of(target),
        Verdict::of(action(&l.on_delete) == action(&r.on_delete)),
        on_update,
    ]
}

/// Without line breaks, repeated spaces and parentheses around the whole.
pub(super) fn squeeze(text: &str) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    strip_parentheses(&words).to_string()
}

pub(super) fn strip_parentheses(text: &str) -> &str {
    let mut text = text.trim();
    while let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        // The first one may already be closed in the middle.
        let (mut depth, mut quoted) = (0, false);
        for c in inner.chars() {
            match c {
                '\'' => quoted = !quoted,
                '(' if !quoted => depth += 1,
                ')' if !quoted => depth -= 1,
                _ => {}
            }
            if depth < 0 {
                return text;
            }
        }
        text = inner.trim();
    }
    text
}

/// The width that MySQL used to give to integers means nothing. Only `tinyint(1)` says something: it is a boolean.
fn plain_type(ty: &str) -> String {
    let ty = ty.to_lowercase();
    match (ty.find("int("), ty.find(')')) {
        (Some(at), Some(end)) if !ty.starts_with("tinyint(1)") => format!("{}{}", &ty[..at + 3], &ty[end + 1..]),
        _ => ty,
    }
}

/// What a type means, whatever its engine calls it.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Meaning {
    /// Digits that fit, and whether it holds negative numbers.
    Integer(u32, bool),
    /// Digits before and after the point; `None` when there is no limit.
    Decimal(Option<(u32, u32)>),
    Float(u32),
    Bool,
    /// `None` when there is no limit; fixed ones are filled up with spaces.
    Text(Option<u32>, bool),
    Binary(Option<u32>, bool),
    Date,
    Time,
    /// Oracle's DATE, which has a time.
    DateTime,
    Timestamp { precision: u32, zone: bool },
    Uuid,
    Json,
    Xml,
    Choice,
    Other(String),
}

pub(super) fn meaning(engine: Engine, ty: &str) -> Meaning {
    use Meaning::*;
    let ty = ty.trim().to_lowercase();
    let (name, arguments, rest) = match ty.split_once('(') {
        Some((name, rest)) => {
            let (arguments, rest) = rest.split_once(')').unwrap_or((rest, ""));
            (format!("{}{rest}", name.trim_end()), arguments.to_string(), rest.to_string())
        }
        None => (ty.clone(), String::new(), String::new()),
    };
    let number = |ix: usize| {
        let digits: String = arguments.split(',').nth(ix)?.trim().chars().take_while(char::is_ascii_digit).collect();
        digits.parse::<u32>().ok()
    };
    let first = number(0);
    let other = || Other(ty.clone());
    if ty.ends_with(']') || ty.starts_with('[') {
        return other();
    }
    let signed = !name.contains("unsigned");
    let name = name.replace(" unsigned", "").replace(" zerofill", "");
    match (engine, name.as_str()) {
        (Engine::MySql, "tinyint") if first == Some(1) => Bool,
        (Engine::MySql, "bit") if first.unwrap_or(1) == 1 => Bool,
        (Engine::MySql, "float") => Float(32),
        (Engine::MySql, "double") => Float(64),
        (Engine::MySql, "year") => Integer(4, true),
        (Engine::MySql, "enum" | "set") => Choice,
        (Engine::MySql, "timestamp" | "datetime") => Timestamp { precision: first.unwrap_or(0), zone: false },
        (Engine::MySql, "decimal") => Decimal(Some((first.unwrap_or(10), number(1).unwrap_or(0)))),
        (Engine::SqlServer, "bit") => Bool,
        (Engine::SqlServer, "tinyint") => Integer(3, false),
        (Engine::SqlServer, "money") => Decimal(Some((19, 4))),
        (Engine::SqlServer, "smallmoney") => Decimal(Some((10, 4))),
        (Engine::SqlServer, "float") => Float(64),
        (Engine::SqlServer, "timestamp" | "rowversion") => Binary(Some(8), true),
        (Engine::SqlServer, "smalldatetime") => Timestamp { precision: 0, zone: false },
        (Engine::SqlServer, "datetime") => Timestamp { precision: 3, zone: false },
        (Engine::Postgres, "money") => Decimal(Some((19, 2))),
        (Engine::Oracle, "number") => Decimal(first.map(|p| (p, number(1).unwrap_or(0)))),
        (Engine::Oracle, "float") => Float(64),
        (Engine::Oracle, "date") => DateTime,
        (_, "tinyint") => Integer(3, signed),
        (_, "smallint") => Integer(5, signed),
        (_, "mediumint") => Integer(7, signed),
        (_, "int" | "integer") => Integer(10, signed),
        (_, "bigint") => Integer(19, signed),
        (_, "decimal" | "numeric") => Decimal(first.map(|p| (p, number(1).unwrap_or(0)))),
        (_, "real" | "binary_float") => Float(32),
        (_, "double precision" | "binary_double") => Float(64),
        (_, "boolean") => Bool,
        (_, "char" | "nchar" | "character") => Text(first.or(Some(1)), true),
        (_, "varchar" | "nvarchar" | "varchar2" | "nvarchar2" | "character varying") => Text(first, false),
        (_, "text" | "ntext" | "tinytext" | "mediumtext" | "longtext" | "clob" | "nclob" | "long" | "citext") => Text(None, false),
        (Engine::Postgres, "name") => Text(Some(63), false),
        (_, "binary") => Binary(first.or(Some(1)), true),
        (_, "varbinary" | "raw") => Binary(first, false),
        (_, "image" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "bytea" | "long raw" | "bfile") => Binary(None, false),
        (_, "date") => Date,
        (_, name) if name == "time" || name.starts_with("time with") => Time,
        (_, name) if name == "datetime2" || name == "datetimeoffset" || name.starts_with("timestamp") => Timestamp {
            precision: first.unwrap_or(if name.starts_with("datetime") { 7 } else { 6 }),
            zone: name == "datetimeoffset" || name.contains("with time zone") || name.contains("with local time zone"),
        },
        (_, "uniqueidentifier" | "uuid") => Uuid,
        (_, "json" | "jsonb") => Json,
        (_, "xml" | "xmltype") => Xml,
        _ if rest.is_empty() => other(),
        _ => other(),
    }
}

pub(super) fn compare_types(rules: Rules, left: &str, right: &str) -> Verdict {
    let (l, r) = (meaning(rules.left, left), meaning(rules.right, right));
    // The type that a script would choose may still be another one, when the engine has nothing closer.
    let is_closest = |engine, from: &Meaning, to: &Meaning| translated(engine, from).is_some_and(|ty| meaning(engine, &ty) == *to);
    match judge_types(&l, &r) {
        Verdict::Different if is_closest(rules.right, &l, &r) || is_closest(rules.left, &r, &l) => Verdict::Approximate,
        verdict => verdict,
    }
}

/// The most characters a limited text of the usual engines has. Beyond it, others need one without a limit.
const LONG_TEXT: u32 = 2_000;

fn judge_types(left: &Meaning, right: &Meaning) -> Verdict {
    use Meaning::*;
    use Verdict::{Approximate, Different, Same};
    if left == right {
        // Unknown types of two engines can have the same name by chance.
        return if matches!(left, Other(_) | Choice) { Approximate } else { Same };
    }
    let verdict = |approximate: bool| if approximate { Approximate } else { Different };
    // In either order.
    let ordered = [(left, right), (right, left)].into_iter().find_map(|(a, b)| {
        Some(match (a, b) {
            (Integer(x, _), Integer(y, _)) => verdict(x == y),
            (Integer(digits, _), Decimal(Some((p, 0)))) => if digits == p { Same } else { verdict(p > digits) },
            (Integer(..) | Float(_), Decimal(None)) => Approximate,
            (Decimal(None), Decimal(Some(_))) => Approximate,
            (Bool, Integer(3, _) | Decimal(Some((1, 0)))) => Approximate,
            (Text(None, _), Text(Some(n), false)) => verdict(*n >= LONG_TEXT),
            (Text(Some(x), _), Text(Some(y), _)) => verdict(x == y),
            (Binary(None, _), Binary(Some(n), false)) => verdict(*n >= LONG_TEXT),
            (Binary(Some(x), _), Binary(Some(y), _)) => verdict(x == y),
            (DateTime, Date) => Approximate,
            (DateTime, Timestamp { zone, .. }) => verdict(!zone),
            (Timestamp { zone: x, .. }, Timestamp { zone: y, .. }) => verdict(x == y),
            (Uuid, Text(Some(32 | 36), _) | Binary(Some(16), _)) => Approximate,
            (Json | Xml, Text(None, _)) => Approximate,
            (Choice, Text(..)) => Approximate,
            _ => return None,
        })
    });
    ordered.unwrap_or(Different)
}

fn compare_defaults(rules: Rules, left: &str, right: &str) -> Verdict {
    let number = |text: &str| strip_parentheses(text).parse::<f64>().ok();
    if squeeze(left) == squeeze(right) || number(left).is_some_and(|l| number(right) == Some(l)) {
        return Verdict::Same;
    }
    if !rules.crosses() {
        return Verdict::Different;
    }
    let (l, r) = (plain_default(left), plain_default(right));
    let is_value = |d: &str| d.starts_with('\'') || d.parse::<f64>().is_ok();
    match l == r || number(&l).is_some_and(|l| number(&r) == Some(l)) {
        true => Verdict::Same,
        // Expressions have too many forms to say that they differ.
        false if !l.is_empty() && !r.is_empty() && !(is_value(&l) && is_value(&r)) => Verdict::Approximate,
        false => Verdict::Different,
    }
}

/// The same for defaults that mean the same in different engines, as far as they are simple.
pub(super) fn plain_default(text: &str) -> String {
    let mut text = strip_parentheses(text).to_string();
    // A value with a type behind it, as in `'x'::character varying`.
    let mut quoted = false;
    let cast = text.char_indices().find(|(ix, c)| {
        quoted ^= *c == '\'';
        !quoted && text[*ix..].starts_with("::")
    });
    if let Some((at, _)) = cast {
        text = strip_parentheses(&text[..at]).to_string();
    }
    if let Some(rest) = text.strip_prefix(['N', 'b']).filter(|t| t.starts_with('\'')) {
        text = rest.to_string();
    }
    if text.starts_with('\'') {
        let inner = text.trim_matches('\'');
        return if inner.parse::<f64>().is_ok() { inner.into() } else { text };
    }
    let text = text.to_lowercase();
    let name = text.split('(').next().unwrap_or_default().trim();
    match name {
        "true" => "1",
        "false" => "0",
        "null" => "",
        "getdate" | "sysdatetime" | "current_timestamp" | "now" | "localtimestamp" | "sysdate" | "systimestamp"
        | "transaction_timestamp" => "now",
        "newid" | "newsequentialid" | "gen_random_uuid" | "uuid_generate_v4" | "uuid" | "sys_guid" => "uuid",
        _ => return text,
    }
    .into()
}

/// The lines of a source in the form in which they are compared.
fn comparable(schema: Option<&str>, source: &str) -> Vec<String> {
    let clean = |line: &str| {
        let line = without_definer(&one_space(line.trim_end()));
        schema.map_or(line.clone(), |schema| replace_schema(&line, schema, ""))
    };
    source.trim().lines().map(clean).collect()
}

pub(super) fn same_source(rules: Rules, left: &str, right: &str) -> bool {
    let (l, r) = rules.schemas.unzip();
    comparable(l, left) == comparable(r, right)
}

/// SQL Server keeps `CREATE OR ALTER VIEW` as `CREATE   VIEW`.
fn one_space(line: &str) -> String {
    match line.get(..6).filter(|word| word.eq_ignore_ascii_case("create")) {
        Some(word) if line[6..].starts_with(' ') => format!("{word} {}", line[6..].trim_start()),
        _ => line.into(),
    }
}

/// MySQL notes who created an object, which says nothing about it.
fn without_definer(line: &str) -> String {
    let Some(at) = line.find("DEFINER=") else { return line.to_string() };
    let mut quoted = false;
    let end = line[at..].find(|c| {
        quoted ^= c == '`';
        c == ' ' && !quoted
    });
    format!("{}{}", &line[..at], end.map_or("", |end| &line[at + end + 1..]))
}

/// `with` in place of the schema in front of names.
pub(super) fn replace_schema(line: &str, schema: &str, with: &str) -> String {
    let forms = [format!("[{schema}]."), format!("\"{schema}\"."), format!("`{schema}`."), format!("{schema}.")];
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(first) = rest.chars().next() {
        let in_word = out.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '.' | '$' | '#' | '@'));
        let found = forms.iter().find(|f| !in_word && rest.get(..f.len()).is_some_and(|start| start.eq_ignore_ascii_case(f)));
        let length = match found {
            Some(form) => {
                out.push_str(with);
                form.len()
            }
            None => {
                out.push(first);
                first.len_utf8()
            }
        };
        rest = &rest[length..];
    }
    out
}

/// Two sources side by side. Sources of different engines are not matched with each other.
fn source_lines(rules: Rules, left: &str, right: &str, matched: bool) -> Vec<Line> {
    let (old, new): (Vec<&str>, Vec<&str>) = (left.trim().lines().collect(), right.trim().lines().collect());
    let cells = |lines: &[&str], ix: Option<usize>| {
        ix.and_then(|ix| lines.get(ix)).map(|text| vec![cell(&text.replace('\t', "    "))]).unwrap_or_default()
    };
    let make = |l: Option<usize>, r: Option<usize>, verdict| {
        Line { section: Section::Source, verdict, left: cells(&old, l), right: cells(&new, r) }
    };
    if !matched {
        return (0..old.len().max(new.len())).map(|ix| make(Some(ix), Some(ix), Verdict::Same)).collect();
    }
    let (l, r) = rules.schemas.unzip();
    let (plain_old, plain_new) = (comparable(l, left), comparable(r, right));
    let (plain_old, plain_new): (Vec<&str>, Vec<&str>) =
        (plain_old.iter().map(String::as_str).collect(), plain_new.iter().map(String::as_str).collect());
    let diff = TextDiff::configure().timeout(DIFF_TIME).diff_slices(&plain_old, &plain_new);
    let mut out = Vec::new();
    for op in diff.ops() {
        let (l, r) = (op.old_range(), op.new_range());
        let equal = matches!(op, DiffOp::Equal { .. });
        for ix in 0..l.len().max(r.len()) {
            let (l, r) = (l.clone().nth(ix), r.clone().nth(ix));
            let verdict = match (l, r) {
                _ if equal => Verdict::Same,
                (Some(_), None) => Verdict::OnlyLeft,
                (None, _) => Verdict::OnlyRight,
                _ => Verdict::Different,
            };
            out.push(make(l, r, verdict));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Engine = Engine::SqlServer;
    const PG: Engine = Engine::Postgres;
    const MY: Engine = Engine::MySql;
    const ORA: Engine = Engine::Oracle;

    fn rules(left: Engine, right: Engine) -> Rules<'static> {
        Rules { left, right, schemas: None }
    }

    #[test]
    fn types_of_different_engines_are_compared_by_meaning() {
        use Verdict::{Approximate, Different, Same};
        for (left, l, right, r, expected) in [
            (ORA, "VARCHAR2(50)", MS, "varchar(50)", Same),
            (ORA, "VARCHAR2(50 CHAR)", MS, "nvarchar(50)", Same),
            (ORA, "VARCHAR2(50)", PG, "character varying(60)", Different),
            (ORA, "NUMBER(10)", MS, "int", Same),
            (ORA, "NUMBER(19)", MY, "bigint", Same),
            (ORA, "NUMBER(5)", MS, "int", Different),
            (ORA, "NUMBER(38)", MS, "int", Approximate),
            (ORA, "NUMBER", MS, "decimal(18,2)", Approximate),
            (ORA, "NUMBER(18,2)", MS, "decimal(18,2)", Same),
            (ORA, "NUMBER(18,2)", MS, "decimal(18,3)", Different),
            (ORA, "NUMBER(18,2)", MS, "int", Different),
            (ORA, "NUMBER(1)", MS, "bit", Approximate),
            (ORA, "DATE", MS, "datetime", Approximate),
            (ORA, "DATE", MS, "date", Approximate),
            (ORA, "TIMESTAMP(6) WITH TIME ZONE", PG, "timestamp with time zone", Same),
            (ORA, "TIMESTAMP(6)", MS, "datetime2(7)", Approximate),
            (ORA, "CLOB", MS, "varchar(max)", Same),
            (ORA, "RAW(16)", MS, "uniqueidentifier", Approximate),
            (ORA, "BLOB", MS, "varbinary(max)", Same),
            (MS, "varchar(max)", PG, "text", Same),
            (MS, "varchar(100)", PG, "text", Different),
            (MS, "nvarchar(4000)", PG, "text", Approximate),
            (MS, "char(3)", PG, "character varying(3)", Approximate),
            (MS, "bit", PG, "boolean", Same),
            (MS, "bit", MY, "tinyint(1)", Same),
            (MS, "tinyint", MY, "tinyint(3) unsigned", Same),
            (MS, "int", MY, "int(10) unsigned", Approximate),
            (MS, "int", MY, "int", Same),
            (MS, "int", PG, "bigint", Different),
            (MS, "float", PG, "double precision", Same),
            (MS, "real", PG, "double precision", Different),
            (MS, "datetimeoffset(7)", PG, "timestamp without time zone", Different),
            (MS, "time(7)", PG, "time without time zone", Same),
            (MS, "uniqueidentifier", PG, "uuid", Same),
            (MS, "date", PG, "date", Same),
            (MS, "date", PG, "integer", Different),
            (PG, "jsonb", MY, "json", Same),
            (PG, "integer[]", MY, "int", Different),
            (MY, "enum('a','b')", PG, "character varying(5)", Approximate),
            (MS, "[dbo].[Money]", PG, "numeric(19,4)", Different),
        ] {
            assert_eq!(compare_types(rules(left, right), l, r), expected, "{l} and {r}");
            assert_eq!(compare_types(rules(right, left), r, l), expected, "{r} and {l}");
        }
        assert_eq!(plain_type("INT(11) unsigned"), "int unsigned");
        assert_eq!(plain_type("tinyint(1)"), "tinyint(1)");
        assert_eq!(plain_type("varchar(10)"), "varchar(10)");
    }

    #[test]
    fn defaults_of_different_engines_are_compared_by_meaning() {
        use Verdict::{Approximate, Different, Same};
        for (l, r, expected) in [
            ("((0))", "0", Same),
            ("((0))", "'0'::smallint", Same),
            ("((0))", "0.00", Same),
            ("((1))", "true", Same),
            ("(N'x')", "'x'::character varying", Same),
            ("('a::b')", "'a::b'", Same),
            ("(getdate())", "now()", Same),
            ("(sysdatetime())", "CURRENT_TIMESTAMP(6)", Same),
            ("(newid())", "gen_random_uuid()", Same),
            ("('x')", "'y'", Different),
            ("('x')", "", Different),
            ("(getdate())", "", Different),
            ("(upper('a'))", "lower('A')", Approximate),
        ] {
            assert_eq!(compare_defaults(rules(MS, PG), l, r), expected, "{l} and {r}");
        }
        assert_eq!(compare_defaults(rules(MS, MS), "((0))", "(0)"), Same);
        assert_eq!(compare_defaults(rules(MS, MS), "(getdate())", "(sysdatetime())"), Different);
        assert_eq!(strip_parentheses("((a) + (b))"), "(a) + (b)");
        assert_eq!(strip_parentheses("(')')"), "')'");
    }

    fn column(name: &str, ty: &str) -> Column {
        Column { name: name.into(), ty: ty.into(), ..Default::default() }
    }

    fn index(name: &str, kind: IndexKind, columns: &[&str]) -> Index {
        Index { name: name.into(), kind, columns: columns.iter().map(|c| (c.to_string(), false)).collect(), ..Default::default() }
    }

    fn table(schema: &str, name: &str, table: Table) -> Object {
        Object { schema: schema.into(), name: name.into(), kind: ObjectKind::Table, content: Content::Table(table) }
    }

    fn source(schema: &str, name: &str, source: &str) -> Object {
        Object { schema: schema.into(), name: name.into(), kind: ObjectKind::View, content: Content::Source(Some(source.into())) }
    }

    fn side(engine: Engine, schema: Option<&str>, objects: Vec<Object>) -> Structure {
        Structure { engine, schema: schema.map(Into::into), objects }
    }

    fn statuses(c: &Comparison) -> Vec<(&str, Status)> {
        c.pairs.iter().map(|p| (&*c.object(p).name, p.status)).collect()
    }

    #[test]
    fn tables_are_compared_part_by_part() {
        let key = |delete: &str| ForeignKey {
            name: "FK".into(),
            columns: vec!["OwnerId".into()],
            table: "Owner".into(),
            referenced: vec!["Id".into()],
            on_delete: delete.into(),
            ..Default::default()
        };
        let left = Table {
            columns: vec![column("Id", "int"), column("Name", "varchar(50)"), column("Old", "int")],
            indexes: vec![index("PK__Pet__1A2B", IndexKind::Primary, &["Id"]), index("IX", IndexKind::Index, &["Name"])],
            foreign_keys: vec![key("NO ACTION")],
            checks: vec![Rule { name: "CK".into(), source: "([Id]>(0))".into() }],
            triggers: vec![Rule { name: "TR".into(), source: "a\nb\nc".into() }],
        };
        let right = Table {
            columns: vec![column("ID", "int"), column("New", "int"), column("Name", "varchar(60)")],
            indexes: vec![index("PK__Pet__9F8E", IndexKind::Primary, &["Id"]), index("IX", IndexKind::Index, &["Name", "Id"])],
            foreign_keys: vec![key("CASCADE")],
            checks: vec![Rule { name: "CK2".into(), source: "([Id]>(0))".into() }],
            triggers: vec![Rule { name: "tr".into(), source: "a\nB\nc".into() }],
        };
        let c = Comparison::new(
            side(MS, None, vec![table("dbo", "Pet", left.clone())]),
            side(MS, None, vec![table("dbo", "pet", right), table("dbo", "Same", left.clone())]),
        );
        assert_eq!(statuses(&c), [("Pet", Status::Different), ("Same", Status::OnlyRight)]);
        let lines = c.lines(&c.pairs[0]);
        let of = |section| lines.iter().filter(|l| l.section == section).map(|l| l.verdict).collect::<Vec<_>>();
        use Verdict::*;
        assert_eq!(of(Section::Columns), [Same, Different, OnlyLeft, OnlyRight]);
        assert_eq!(of(Section::Indexes), [Same, Different], "names given by the server do not count");
        assert_eq!(of(Section::ForeignKeys), [Different]);
        assert_eq!(of(Section::Checks), [Same]);
        assert_eq!(of(Section::Triggers), [Different, Same, Different, Same], "the name and then the lines");
        let name = lines.iter().find(|l| l.left.first().is_some_and(|c| c.text == "Name")).unwrap();
        let changed: Vec<_> = name.left.iter().filter(|c| c.verdict != Same).map(|c| &*c.text).collect();
        assert_eq!(changed, ["varchar(50)"]);

        let only = c.lines(&c.pairs[1]);
        assert!(only.iter().all(|l| l.verdict == OnlyRight && l.left.is_empty()));
        let both = || side(MS, None, vec![table("dbo", "Pet", left.clone())]);
        assert_eq!(statuses(&Comparison::new(both(), both())), [("Pet", Status::Same)]);
    }

    #[test]
    fn engines_with_other_names_and_habits_match() {
        let oracle = Table {
            columns: vec![Column { automatic: true, ..column("ID", "NUMBER(10)") }, column("OWNER_ID", "NUMBER(10)")],
            indexes: vec![index("SYS_C1", IndexKind::Primary, &["ID"]), index("UQ", IndexKind::UniqueConstraint, &["OWNER_ID"])],
            checks: vec![Rule { name: "CK".into(), source: "id > 0".into() }],
            ..Default::default()
        };
        let key = ForeignKey { name: "fk".into(), columns: vec!["owner_id".into()], table: "owner".into(), ..Default::default() };
        let mysql = Table {
            columns: vec![Column { automatic: true, ..column("id", "int") }, column("owner_id", "int")],
            indexes: vec![
                index("PRIMARY", IndexKind::Primary, &["id"]),
                index("uq", IndexKind::UniqueIndex, &["owner_id"]),
                index("fk", IndexKind::Index, &["owner_id"]),
            ],
            foreign_keys: vec![key.clone()],
            ..Default::default()
        };
        let oracle = Table { foreign_keys: vec![ForeignKey { table: "OWNER".into(), columns: vec!["OWNER_ID".into()], ..key }], ..oracle };
        let c = Comparison::new(
            side(ORA, Some("APP"), vec![table("APP", "PET", oracle.clone()), source("APP", "V", "select 1 from dual")]),
            side(MY, Some("app"), vec![table("app", "pet", mysql), source("app", "v", "select 1")]),
        );
        assert_eq!(statuses(&c), [("PET", Status::Same), ("V", Status::NotCompared)]);

        // The usual schemas of two engines are the same, and one schema is found among all.
        let pet = |schema: &str| table(schema, "pet", Table::default());
        let c = Comparison::new(side(MS, None, vec![pet("dbo"), pet("x")]), side(PG, None, vec![pet("public"), pet("X")]));
        assert_eq!(statuses(&c), [("pet", Status::Same), ("pet", Status::Same)]);
        let c = Comparison::new(side(ORA, Some("APP"), vec![pet("APP")]), side(MS, None, vec![pet("a"), pet("dbo"), pet("z")]));
        assert_eq!(c.pairs.iter().find(|p| p.left.is_some()).unwrap().right, Some(1));
        let c = Comparison::new(side(ORA, Some("Z"), vec![pet("Z")]), side(MS, None, vec![pet("a"), pet("dbo"), pet("z")]));
        assert_eq!(c.pairs.iter().find(|p| p.left.is_some()).unwrap().right, Some(2));
    }

    #[test]
    fn sources_are_compared_without_what_says_nothing() {
        let view = |schema: &str, text: &str| side(PG, Some(schema), vec![source(schema, "v", text)]);
        let status = |l: Structure, r: Structure| Comparison::new(l, r).pairs[0].status;
        assert_eq!(status(view("a", "CREATE VIEW a.v AS  \r\nSELECT 1\n"), view("b", "CREATE VIEW b.v AS\nSELECT 1")), Status::Same);
        assert_eq!(status(view("a", "SELECT data.x"), view("b", "SELECT datb.x")), Status::Different);
        assert_eq!(replace_schema("select [a].t, \"A\".t, a.t, ba.t, x.a.t", "a", ""), "select t, t, t, ba.t, x.a.t");
        assert_eq!(without_definer("CREATE DEFINER=`a b`@`%` VIEW"), "CREATE VIEW");
        let hidden = |schema: &str| Object { content: Content::Source(None), ..source(schema, "v", "") };
        let c = Comparison::new(side(MS, None, vec![hidden("dbo")]), side(MS, None, vec![hidden("dbo")]));
        assert_eq!(c.pairs[0].status, Status::NotCompared, "hidden sources are not the same");

        let c = Comparison::new(view("a", "one\ntwo\nfour"), view("b", "one\n2\nthree\nfour"));
        let lines = c.lines(&c.pairs[0]);
        use Verdict::*;
        assert_eq!(lines.iter().map(|l| l.verdict).collect::<Vec<_>>(), [Same, Different, OnlyRight, Same]);
        assert_eq!((lines[2].left.len(), &*lines[2].right[0].text), (0, "three"));
    }
}
