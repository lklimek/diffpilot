//! `analyse_flow` checks: locations in the pinned trees, step and annotation rules, references and edges,
//! thread aliases, move claims and coverage of the flow's changed lines; then the derived graph, step ids,
//! trimmed ranges and move facts. The diff and the steps are indexed once and every lookup is a binary search, so
//! every pass is O(n log n) in the size of the diff and the output; move claims are checked by `MovesReport`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use contracts::agent::analyse_flow::{AgentIncidental, AgentStep, FlowAnalysisOutput};
use contracts::api::tour::{FlowGraph, GraphEdge, GraphNode};
use contracts::common::{
    AnnotationType, Basis, Blocking, Flag, FlagLevel, FragmentKind, LineRange, LineSide, RiskBand,
};
use contracts::ids::StepId;

use super::spans::{self, Span};
use super::{
    FileFacts, FlowContext, Issues, VerifiedFlow, VerifyError, VerifyIssueKind, plain, side_name,
    wording,
};
use crate::diff::FileDiff;
use crate::moves::{ConfirmedMove, MovesReport};

/// Removed base lines, the deletion marker they show at, and the file's head path.
type Removed<'a> = (Span, u32, Option<&'a str>);

/// Spans a step or reference message lists before "and more": messages stay short however wide the range.
const MESSAGE_SPANS: usize = 3;

/// Most flags (with a level) one step may raise.
pub const MAX_FLAGS_PER_STEP: usize = 5;
/// Fewest and most scenario steps of a flag.
pub const FLAG_SCENARIO_STEPS: std::ops::RangeInclusive<usize> = 2..=7;
/// Longest flag title, in characters.
pub const MAX_FLAG_TITLE_CHARS: usize = 160;
/// Longest scenario step or `not_checked` line of a flag, in characters.
pub const MAX_FLAG_LINE_CHARS: usize = 300;
/// Shortest scenario step of a flag, in characters.
const MIN_FLAG_STEP_CHARS: usize = 10;
/// Shortest risk class after a flag title's "Potential " prefix, in characters.
const MIN_FLAG_CLASS_CHARS: usize = 3;
/// Title prefixes of a flag: English, and the Polish forms of "Potential".
const FLAG_TITLE_PREFIXES: [&str; 4] =
    ["Potential ", "Potencjalny ", "Potencjalna ", "Potencjalne "];

/// The changed lines of the diff, indexed by side and path.
struct Changes<'a> {
    /// Changed lines per path: added head lines and removed base lines.
    lines: HashMap<&'a str, [Vec<Span>; 2]>,
    /// Deletion markers per head path, ascending.
    markers: HashMap<&'a str, Vec<u32>>,
    /// Removed lines per base path with their marker and the file's head path, ascending.
    removed: HashMap<&'a str, Vec<Removed<'a>>>,
}

impl<'a> Changes<'a> {
    fn new(files: &'a [FileDiff]) -> Self {
        let mut changes = Self {
            lines: HashMap::new(),
            markers: HashMap::new(),
            removed: HashMap::new(),
        };
        for file in files {
            let head = file.path_on(LineSide::Head);
            for hunk in &file.hunks {
                let added = spans::hunk_spans(hunk, true);
                let removed = spans::hunk_spans(hunk, false);
                if let Some(head) = head {
                    changes.lines.entry(head).or_default()[0].extend(&added);
                    if !removed.is_empty() {
                        let markers = changes.markers.entry(head).or_default();
                        markers.push(hunk.deletion_marker());
                    }
                }
                if let Some(base) = file.path_on(LineSide::Base) {
                    changes.lines.entry(base).or_default()[1].extend(&removed);
                    let marker = hunk.deletion_marker();
                    let entries = changes.removed.entry(base).or_default();
                    entries.extend(removed.iter().map(|&span| (span, marker, head)));
                }
            }
        }
        for lines in changes.lines.values_mut().flatten() {
            *lines = spans::merge(std::mem::take(lines));
        }
        for markers in changes.markers.values_mut() {
            markers.sort_unstable();
            markers.dedup();
        }
        for removed in changes.removed.values_mut() {
            removed.sort_unstable_by_key(|&(span, _, _)| span);
        }
        changes
    }

    fn lines(&self, side: LineSide, path: &str) -> &[Span] {
        let index = usize::from(side == LineSide::Base);
        self.lines
            .get(path)
            .map_or(&[], |lines| lines[index].as_slice())
    }

    fn markers(&self, path: &str) -> &[u32] {
        self.markers.get(path).map_or(&[], Vec::as_slice)
    }
}

pub(super) fn flow(
    output: &FlowAnalysisOutput,
    context: FlowContext<'_>,
) -> Result<VerifiedFlow, VerifyError> {
    let changes = Changes::new(context.diff.files());
    let mut issues = Issues::default();
    let flow_id = &context.planned.id;
    if output.steps.is_empty() {
        issues.push(
            VerifyIssueKind::AssessmentMissing,
            "steps: a flow needs at least one assessed step to supply its risk and basis"
                .to_owned(),
        );
    }
    if &output.flow_id != flow_id {
        let message = format!(
            "flow_id: the output is for {} but this job analyses {flow_id}",
            output.flow_id
        );
        issues.push(VerifyIssueKind::UnknownReference, message);
    }
    let intro = &output.introduction;
    issues.text("introduction.problem_before", &intro.problem_before);
    issues.text("introduction.change", &intro.change);
    issues.text(
        "introduction.example_before_after",
        &intro.example_before_after,
    );

    let mut local: HashMap<&str, usize> = HashMap::new();
    for (index, step) in output.steps.iter().enumerate() {
        let at = format!("steps[{index}] \"{}\"", step.id);
        if let Some(parent) = step.parent_step.as_deref()
            && !local.contains_key(parent)
        {
            issues.push(
                VerifyIssueKind::UnknownReference,
                format!("{at}.parent_step: {parent} must name an earlier step in this flow"),
            );
        }
        if step.id.trim().is_empty() {
            issues.push(VerifyIssueKind::EmptyText, format!("{at}.id is empty"));
        } else if local.insert(&step.id, index).is_some() {
            let message = format!("{at}: step id {} is used twice", step.id);
            issues.push(VerifyIssueKind::DuplicateId, message);
        }
        check_step(&mut issues, context, &changes, &at, step);
    }
    let confirmed: Vec<Option<ConfirmedMove>> = output
        .steps
        .iter()
        .map(|step| confirm(context.moves, step))
        .collect();
    let unknown_step = |id: &str| !local.contains_key(id);
    for (index, edge) in output.edges.iter().enumerate() {
        if let Some(label) = &edge.label {
            issues.reviewer_text(&format!("edges[{index}].label"), label);
        }
        for end in [&edge.from_step_id, &edge.to_step_id] {
            if unknown_step(end) {
                let message = format!("edges[{index}]: {end} is not a step id of this output");
                issues.push(VerifyIssueKind::DanglingEdge, message);
            }
        }
    }
    for (index, impact) in output.impact_refs.iter().enumerate() {
        let at = format!("impact_refs[{index}]");
        if unknown_step(&impact.step_id) {
            let message = format!(
                "{at}: step_id {} is not a step id of this output",
                impact.step_id
            );
            issues.push(VerifyIssueKind::UnknownReference, message);
        }
        let lines = (impact.start_line, impact.end_line);
        if issues.location(context.facts, &at, LineSide::Head, &impact.file, lines) {
            let inside = spans::overlapping(changes.lines(LineSide::Head, &impact.file), lines);
            if !inside.is_empty() {
                let clipped = inside
                    .iter()
                    .map(|&(first, last)| (first.max(lines.0), last.min(lines.1)));
                let changed = spans::describe_first(clipped, MESSAGE_SPANS);
                let message = format!(
                    "{at}: lines {changed} of {} are changed lines of this pull request; impact_refs name \
                     unchanged code outside the diff (changed lines belong in steps)",
                    impact.file
                );
                issues.push(VerifyIssueKind::ImpactInsideDiff, message);
            }
        }
        issues.text(&format!("{at}.reason"), &impact.reason);
    }
    for (index, pattern) in output.pattern_repetitions.iter().enumerate() {
        let at = format!("pattern_repetitions[{index}]");
        if unknown_step(&pattern.explained_in_step_id) {
            let id = &pattern.explained_in_step_id;
            let message =
                format!("{at}: explained_in_step_id {id} is not a step id of this output");
            issues.push(VerifyIssueKind::UnknownReference, message);
        }
        issues.text(&format!("{at}.description"), &pattern.description);
        for (number, site) in pattern.sites.iter().enumerate() {
            let at = format!("{at}.sites[{number}]");
            let lines = (site.start_line, site.end_line);
            issues.location(context.facts, &at, site.side, &site.file, lines);
        }
    }
    let planned_of = |side: LineSide, file: &str| -> Vec<Span> {
        let planned = context.plan.flow_lines.get(flow_id).into_iter().flatten();
        let ranges = planned.filter(|lines| lines.side == side && lines.file == file);
        spans::merge(
            ranges
                .flat_map(|lines| spans::from_ranges(&lines.ranges))
                .collect(),
        )
    };
    let mut incidental_lines = 0u32;
    for (index, incidental) in output.incidentals.iter().enumerate() {
        let at = format!("incidentals[{index}]");
        issues.text(&format!("{at}.text"), &incidental.text);
        let (side, file) = (incidental.side, incidental.file.as_str());
        let lines = (incidental.start_line, incidental.end_line);
        if !issues.location(context.facts, &at, side, file, lines) {
            continue;
        }
        let changed: Vec<Span> = spans::overlapping(changes.lines(side, file), lines)
            .iter()
            .map(|&(first, last)| (first.max(lines.0), last.min(lines.1)))
            .collect();
        if changed.is_empty() || !spans::subtract(&changed, &planned_of(side, file)).is_empty() {
            let message = format!(
                "{at}: lines {}-{} of {file} hold no changed lines of this flow, or changed lines of another flow; an \
                 incidental change names changed lines of this flow",
                lines.0, lines.1
            );
            issues.push(VerifyIssueKind::IncidentalOutsideFlow, message);
        }
        let count: u32 = changed.iter().map(|&(first, last)| last - first + 1).sum();
        incidental_lines = incidental_lines.saturating_add(count);
        if count > MAX_INCIDENTAL_LINES {
            let message = format!(
                "{at}: lines {}-{} of {file} hold {count} changed lines; an incidental change covers at most \
                 {MAX_INCIDENTAL_LINES}: explain larger changes in steps",
                lines.0, lines.1
            );
            issues.push(VerifyIssueKind::IncidentalTooLarge, message);
        }
        let length = incidental.text.chars().count();
        if length > MAX_INCIDENTAL_TEXT {
            let message = format!(
                "{at}.text has {length} characters; write one sentence of at most {MAX_INCIDENTAL_TEXT}"
            );
            issues.push(VerifyIssueKind::IncidentalTooLarge, message);
        }
        if owned_by_step(output, &changes, &confirmed, side, file, lines) {
            let message = format!(
                "{at}: lines {}-{} of {file} belong to a step (its lines, removed lines at its deletion marker or a \
                 moved step's original); a changed line is in a step or an incidental change, not both",
                lines.0, lines.1
            );
            issues.push(VerifyIssueKind::IncidentalOverlapsStep, message);
        }
    }
    if incidental_lines > MAX_FLOW_INCIDENTAL_LINES {
        let message = format!(
            "incidentals: they hold {incidental_lines} changed lines in all; the incidental changes of a flow cover at \
             most {MAX_FLOW_INCIDENTAL_LINES}: explain larger changes in steps"
        );
        issues.push(VerifyIssueKind::IncidentalTooLarge, message);
    }
    let mut sections: Vec<(usize, &AgentIncidental)> =
        output.incidentals.iter().enumerate().collect();
    sections.sort_by_key(|(_, item)| (item.side, item.file.as_str(), item.start_line));
    for pair in sections.windows(2) {
        let [(_, before), (index, after)] = pair else {
            continue;
        };
        if before.side == after.side
            && before.file == after.file
            && after.start_line <= before.end_line.saturating_add(1)
        {
            let message = format!(
                "incidentals[{index}]: lines {}-{} of {} are adjacent to or overlap lines {}-{}; merge them into one \
                 incidental change of at most {MAX_INCIDENTAL_LINES} changed lines, or explain them in a step",
                after.start_line, after.end_line, after.file, before.start_line, before.end_line
            );
            issues.push(VerifyIssueKind::IncidentalTooLarge, message);
        }
    }
    let mut answered = BTreeSet::new();
    for (index, thread) in output.thread_statuses.iter().enumerate() {
        let at = format!("thread_statuses[{index}]");
        let alias = &thread.thread_alias;
        if !context.thread_aliases.contains(alias) {
            let message = format!("{at}: thread {alias} was not listed for this flow");
            issues.push(VerifyIssueKind::UnknownThread, message);
        } else if !answered.insert(alias.as_str()) {
            let message = format!("{at}: thread {alias} has a second status");
            issues.push(VerifyIssueKind::DuplicateId, message);
        }
        issues.text(&format!("{at}.reason"), &thread.reason);
    }
    for alias in context.thread_aliases {
        if !answered.contains(alias.as_str()) {
            let message = format!("thread_statuses: listed thread {alias} has no status");
            issues.push(VerifyIssueKind::ThreadStatusMissing, message);
        }
    }
    for ((side, file), lines) in uncovered(output, context, &changes, &confirmed) {
        let side = side_name(side);
        let lines = spans::describe(&lines);
        let message = format!(
            "{side} lines {lines} of {file} are changed lines of this flow outside every step (removed lines: in a \
             base step or at their deletion marker inside a head step)"
        );
        issues.push(VerifyIssueKind::ChangedLineUncovered, message);
    }
    issues.finish(())?;
    Ok(verified(output, context, &changes, confirmed))
}

/// Most changed lines one incidental change covers.
const MAX_INCIDENTAL_LINES: u32 = 15;
/// Most changed lines all incidental changes of one flow cover.
const MAX_FLOW_INCIDENTAL_LINES: u32 = 40;
/// Most characters of an incidental change's sentence.
const MAX_INCIDENTAL_TEXT: usize = 240;

/// Whether a step owns a changed line of `file` on `side` in `lines`, by the coverage rule of [`uncovered`]: inside
/// the step's range, a confirmed move's original, or removed lines at a deletion marker inside a head step.
fn owned_by_step(
    output: &FlowAnalysisOutput,
    changes: &Changes<'_>,
    confirmed: &[Option<ConfirmedMove>],
    side: LineSide,
    file: &str,
    lines: Span,
) -> bool {
    let holds = |side: LineSide, file: &str, span: Span| {
        output.steps.iter().any(|step| {
            step.side == side
                && step.file == file
                && step.start_line <= span.1
                && span.0 <= step.end_line
        })
    };
    if holds(side, file, lines) {
        return true;
    }
    if side == LineSide::Head {
        return false;
    }
    let moved = confirmed.iter().flatten().any(|moved| {
        moved.fact.from.file == file
            && moved
                .covered_base_lines
                .iter()
                .any(|&line| lines.0 <= line && line <= lines.1)
    });
    let removed = changes.removed.get(file).map_or(&[][..], Vec::as_slice);
    let from = removed.partition_point(|&((_, end), _, _)| end < lines.0);
    moved
        || removed[from..]
            .iter()
            .take_while(|&&((start, _), _, _)| start <= lines.1)
            .any(|&(_, marker, head)| {
                head.is_some_and(|head| holds(LineSide::Head, head, spans::marker_gap(marker)))
            })
}

/// The flow's planned changed lines outside every step of `output`.
pub(super) fn uncovered_lines(
    output: &FlowAnalysisOutput,
    context: FlowContext<'_>,
) -> BTreeMap<(LineSide, String), Vec<Span>> {
    let changes = Changes::new(context.diff.files());
    let confirmed: Vec<Option<ConfirmedMove>> = output
        .steps
        .iter()
        .map(|step| confirm(context.moves, step))
        .collect();
    uncovered(output, context, &changes, &confirmed)
}

fn check_step(
    issues: &mut Issues,
    context: FlowContext<'_>,
    changes: &Changes<'_>,
    at: &str,
    step: &AgentStep,
) {
    let texts = [
        ("title", &step.title),
        ("called_by", &step.called_by),
        ("decides", &step.decides),
        ("next", &step.next),
        ("why", &step.why),
    ];
    for (field, text) in texts {
        let at = format!("{at}.{field}");
        // Connections stay empty at a flow boundary: no edge to derive them from.
        if matches!(field, "called_by" | "next") {
            issues.reviewer_text(&at, text);
        } else {
            issues.text(&at, text);
        }
    }
    let (start, end) = (step.start_line, step.end_line);
    let located = issues.location(context.facts, at, step.side, &step.file, (start, end));
    if step.side == LineSide::Base {
        if step.kind != FragmentKind::DeletedSite {
            let message = format!(
                "{at}: a base-side step shows removed code without a head line and must be deleted_site; \
                 otherwise use side head"
            );
            issues.push(VerifyIssueKind::BaseSideMisused, message);
        } else if located {
            let mut kept =
                spans::gaps(changes.lines(LineSide::Base, &step.file), (start, end)).peekable();
            if kept.peek().is_some() {
                let lines = spans::describe_first(kept, MESSAGE_SPANS);
                let message = format!(
                    "{at}: base lines {lines} of {} were not removed by this pull request; a base-side step holds \
                     removed lines only",
                    step.file
                );
                issues.push(VerifyIssueKind::BaseSideMisused, message);
            }
        }
    }
    if let Some(symbol) = &step.symbol {
        issues.reviewer_text(&format!("{at}.symbol"), symbol);
    }
    check_move_claim(issues, context, at, step);
    for (number, annotation) in step.annotations.iter().enumerate() {
        let at = format!("{at}.annotations[{number}]");
        let (first, last) = (annotation.start_line, annotation.end_line);
        if first > last || first < start || last > end {
            let message =
                format!("{at}: lines {first}-{last} are outside the step's lines {start}-{end}");
            issues.push(VerifyIssueKind::LineOutOfRange, message);
        }
        for (field, text) in [("was", &annotation.was), ("is", &annotation.is)] {
            issues.reviewer_text(&format!("{at}.{field}"), text);
        }
        if let Some(text) = &annotation.text {
            issues.reviewer_text(&format!("{at}.text"), text);
        }
        if annotation.kind == AnnotationType::Behaviour
            && (annotation.was.trim().is_empty() || annotation.is.trim().is_empty())
        {
            let message =
                format!("{at}: was and is must both describe the behaviour of these lines");
            issues.push(VerifyIssueKind::BehaviourMissing, message);
        }
        if annotation.kind != AnnotationType::Behaviour
            && (!annotation.was.is_empty() || !annotation.is.is_empty())
        {
            issues.push(VerifyIssueKind::RemarkMismatch,
                format!("{at}: was and is must be empty strings on a consequence, flag or note; put its content in text"));
        }
        let blank_text = annotation
            .text
            .as_deref()
            .is_none_or(|text| text.trim().is_empty());
        match annotation.kind {
            AnnotationType::Behaviour if annotation.text.is_some() => {
                let message = format!(
                    "{at}: text must be null on a behaviour annotation (its content is was and is)"
                );
                issues.push(VerifyIssueKind::RemarkMismatch, message);
            }
            AnnotationType::Consequence | AnnotationType::Flag | AnnotationType::Note
                if blank_text =>
            {
                let message = format!("{at}: a consequence, flag or note needs its text");
                issues.push(VerifyIssueKind::RemarkMismatch, message);
            }
            _ => {}
        }
        match (annotation.kind, &annotation.flag) {
            (AnnotationType::Flag, Some(flag)) => {
                check_flag(
                    issues,
                    &at,
                    annotation.text.as_deref().unwrap_or_default(),
                    flag,
                );
            }
            // A flag without details was stored before levels; the flow file grammar requires them in new output.
            (_, None) => {}
            (_, Some(_)) => {
                let message =
                    format!("{at}: level, scenario and not_checked belong only to a flag");
                issues.push(VerifyIssueKind::RemarkMismatch, message);
            }
        }
        if annotation.basis == Basis::Fact && annotation.evidence.is_empty() {
            let message = format!(
                "{at}: basis fact needs at least one evidence line that was read; otherwise use inference"
            );
            issues.push(VerifyIssueKind::FactWithoutEvidence, message);
        }
        issues.evidence(context.facts, &at, &annotation.evidence);
    }
    let flags = || {
        step.annotations
            .iter()
            .filter_map(|note| note.flag.as_ref())
    };
    let raised = flags().count();
    if raised > MAX_FLAGS_PER_STEP {
        let message = format!(
            "{at}: {raised} flags; raise at most {MAX_FLAGS_PER_STEP} per step, the strongest, and keep weaker \
             remarks as notes"
        );
        issues.push(VerifyIssueKind::FlagInvalid, message);
    }
    let red = flags().any(|flag| flag.level == FlagLevel::Red);
    if red
        && step
            .assessment
            .as_ref()
            .is_some_and(|a| a.risk == RiskBand::Low)
    {
        let message = format!(
            "{at}.assessment: a step with a red flag is not rated low; rate it medium or high, or lower the flag \
             to yellow"
        );
        issues.push(VerifyIssueKind::RedFlagOnLowStep, message);
    }
    if step.assessment.is_none() {
        issues.push(VerifyIssueKind::AssessmentMissing,
            format!("{at}.assessment is required: rate what this change may break or leave wrong, with risk and one sentence reason for low; above low include basis, unchecked aspects, origin and blocking"));
    }
    if let Some(assessment) = &step.assessment {
        let at = format!("{at}.assessment");
        issues.text(&format!("{at}.reason"), &assessment.reason);
        for (field, text) in [
            ("headline", &assessment.headline),
            ("basis_note", &assessment.basis_note),
            ("not_checked", &assessment.not_checked),
        ] {
            if let Some(text) = text {
                issues.text(&format!("{at}.{field}"), text);
            } else if assessment.risk != RiskBand::Low {
                issues.push(
                    VerifyIssueKind::AssessmentMissing,
                    format!("{at}.{field} is required above low"),
                );
            }
        }
        if assessment.risk != RiskBand::Low
            && (assessment.origin.is_none() || assessment.blocking.is_none())
        {
            issues.push(
                VerifyIssueKind::AssessmentMissing,
                format!("{at}: origin and blocking are required above low"),
            );
        }
        if let Some(correction) = &assessment.smallest_correction {
            issues.text(&format!("{at}.smallest_correction"), correction);
        }
        let correction = assessment
            .smallest_correction
            .as_deref()
            .is_some_and(concrete_action);
        let flagged = step.annotations.iter().any(|note| {
            note.kind == AnnotationType::Flag
                && note.text.as_deref().is_some_and(concrete_action)
                && !note.evidence.is_empty()
        });
        if (assessment.blocking == Some(Blocking::FollowUp) && !correction)
            || (assessment.risk != RiskBand::Low && !correction && !flagged)
        {
            issues.push(VerifyIssueKind::AssessmentActionMissing,
                format!("{at}: follow_up needs a named action in smallest_correction; a non-low risk needs a concrete correction or an evidenced flag on this step; rate only unresolved risk introduced or left by this change"));
        }
    }
}

/// A flag states a risk (brief §1 addendum 2026-11-18): level red or yellow, a "Potential …" title, 2 to 7
/// one-line scenario steps and one line of what was not checked, all plain text.
fn check_flag(issues: &mut Issues, at: &str, title: &str, flag: &Flag) {
    let mut invalid = |field: &str, problem: String| {
        issues.push(
            VerifyIssueKind::FlagInvalid,
            format!("{at}.{field}: {problem}"),
        );
    };
    if flag.level == FlagLevel::Unknown {
        invalid("level", "write red or yellow".to_owned());
    }
    let class = FLAG_TITLE_PREFIXES
        .iter()
        .find_map(|prefix| title.trim_start().strip_prefix(prefix))
        .map(|rest| rest.trim().trim_end_matches(':').trim());
    match class {
        None => invalid("text", "a flag's title names the risk class and starts with \"Potential \" (Polish: \"Potencjalny \", \"Potencjalna \" or \"Potencjalne \")".to_owned()),
        Some(class) if class.chars().count() < MIN_FLAG_CLASS_CHARS => invalid(
            "text",
            "name the risk class after \"Potential \", for example \"Potential double send on a late reply:\"".to_owned(),
        ),
        Some(_) => {}
    }
    let steps = flag.scenario.len();
    if !FLAG_SCENARIO_STEPS.contains(&steps) {
        invalid(
            "scenario",
            format!(
                "{steps} steps; write 2 to 7, one per line: who acts, the order of events, the outcome and its cost"
            ),
        );
    }
    let mut lines = vec![("text", title, MAX_FLAG_TITLE_CHARS)];
    lines.extend(
        flag.scenario
            .iter()
            .map(|step| ("scenario", step.as_str(), MAX_FLAG_LINE_CHARS)),
    );
    lines.push((
        "not_checked",
        flag.not_checked.as_str(),
        MAX_FLAG_LINE_CHARS,
    ));
    for (field, text, max) in lines {
        if text.trim().is_empty() {
            invalid(field, "a line is empty".to_owned());
        } else if text.contains('\n') || text.chars().count() > max {
            invalid(field, format!("write one line of at most {max} characters"));
        }
    }
    for (number, step) in flag.scenario.iter().enumerate() {
        let length = step.trim().chars().count();
        if (1..MIN_FLAG_STEP_CHARS).contains(&length) {
            invalid(
                "scenario",
                format!(
                    "step {} is too short; write at least {MIN_FLAG_STEP_CHARS} characters saying who acts and what happens",
                    number + 1
                ),
            );
        }
    }
    for (field, text) in std::iter::once(("not_checked", flag.not_checked.as_str()))
        .chain(flag.scenario.iter().map(|step| ("scenario", step.as_str())))
    {
        issues.reviewer_text(&format!("{at}.{field}"), text);
    }
    for (field, text) in std::iter::once(("text", title))
        .chain(flag.scenario.iter().map(|step| ("scenario", step.as_str())))
        .chain(std::iter::once(("not_checked", flag.not_checked.as_str())))
    {
        if let Some(found) = plain::check(text) {
            let message = format!(
                "{at}.{field} contains {}; write plain text and put code (names, types such as `Vec<u8>`, \
                 expressions) in backticks",
                found.describe()
            );
            issues.push(VerifyIssueKind::MarkupOrLink, message);
        }
    }
}

fn concrete_action(text: &str) -> bool {
    let text = text.trim().trim_end_matches(['.', '?']).to_lowercase();
    !matches!(
        text.as_str(),
        "" | "none"
            | "none given"
            | "n/a"
            | "not applicable"
            | "no correction"
            | "no correction needed"
            | "nothing"
            | "brak"
            | "nie dotyczy"
    )
}

/// `moved_from` is set exactly on `moved` steps and names base lines that exist. When a deterministic moved
/// block contains the whole step, the claim must name that block's file and overlap its base lines
/// (`MovesReport::contradicted_origin`); any other claim (a step wider than a block, across two blocks, without a
/// block, ends that do not correspond) stays an LLM claim without a move fact (`confirm`).
fn check_move_claim(issues: &mut Issues, context: FlowContext<'_>, at: &str, step: &AgentStep) {
    let moved = step.kind == FragmentKind::Moved;
    let Some(from) = &step.moved_from else {
        if moved {
            let message =
                format!("{at}: a moved step needs moved_from (the base location of the block)");
            issues.push(VerifyIssueKind::MoveClaimMismatch, message);
        }
        return;
    };
    if !moved {
        let message = format!("{at}: moved_from is set on a step whose kind is not moved");
        issues.push(VerifyIssueKind::MoveClaimMismatch, message);
    }
    let claimed = (from.base_start, from.base_end);
    let at_from = format!("{at}.moved_from");
    if !issues.location(context.facts, &at_from, LineSide::Base, &from.file, claimed)
        || step.side != LineSide::Head
    {
        return;
    }
    if let Some(origin) = context
        .moves
        .contradicted_origin(&step.file, step_lines(step), from)
    {
        let (file, first, last) = (&origin.file, origin.range.start_line, origin.range.end_line);
        let message = format!(
            "{at_from}: the block moved to these lines comes from {file} base lines {first}-{last}"
        );
        issues.push(VerifyIssueKind::MoveClaimMismatch, message);
    }
}

/// The deterministic confirmation of a `moved` head step's claim: its move fact and the removed base lines it
/// accounts for (`MovesReport::confirm`, the single check of a move claim).
fn confirm(moves: &MovesReport, step: &AgentStep) -> Option<ConfirmedMove> {
    let claim = step
        .moved_from
        .as_ref()
        .filter(|_| step.kind == FragmentKind::Moved && step.side == LineSide::Head)?;
    moves.confirm(&step.file, step_lines(step), claim)
}

fn step_lines(step: &AgentStep) -> LineRange {
    LineRange {
        start_line: step.start_line,
        end_line: step.end_line,
    }
}

/// Planned changed lines of the flow outside every step and incidental change; blank lines need no step, and removed
/// lines of a confirmed move's original belong to the moved step. Interval arithmetic over the planned ranges, the merged
/// step ranges and binary searches into the file's removed spans and blank lines: O((P + S + M) log n + k) for P
/// planned ranges, S steps, M covered move lines and k removed spans and blank lines inside the planned lines.
fn uncovered(
    output: &FlowAnalysisOutput,
    context: FlowContext<'_>,
    changes: &Changes<'_>,
    confirmed: &[Option<ConfirmedMove>],
) -> BTreeMap<(LineSide, String), Vec<Span>> {
    let mut steps: HashMap<(LineSide, String), Vec<Span>> = HashMap::new();
    for step in &output.steps {
        let key = (step.side, step.file.clone());
        steps
            .entry(key)
            .or_default()
            .push((step.start_line, step.end_line));
    }
    for incidental in &output.incidentals {
        let key = (incidental.side, incidental.file.clone());
        let lines = (incidental.start_line, incidental.end_line);
        steps.entry(key).or_default().push(lines);
    }
    for confirmed in confirmed.iter().flatten() {
        let key = (LineSide::Base, confirmed.fact.from.file.clone());
        let lines = crate::lines::ranges(&confirmed.covered_base_lines);
        let covered = lines.iter().map(|r| (r.start_line, r.end_line));
        steps.entry(key).or_default().extend(covered);
    }
    for spans in steps.values_mut() {
        *spans = spans::merge(std::mem::take(spans));
    }
    let steps_of = |side: LineSide, file: &str| {
        let key = (side, file.to_owned());
        steps.get(&key).map_or(&[][..], Vec::as_slice)
    };
    let mut missing = BTreeMap::new();
    let planned = context
        .plan
        .flow_lines
        .get(&context.planned.id)
        .into_iter()
        .flatten();
    for lines in planned {
        let file = lines.file.as_str();
        let mut rest = spans::subtract(
            &spans::from_ranges(&lines.ranges),
            steps_of(lines.side, file),
        );
        if lines.side == LineSide::Base && !rest.is_empty() {
            let removed = changes.removed.get(file).map_or(&[][..], Vec::as_slice);
            let mut at_markers: Vec<Span> = Vec::new();
            for &(first, last) in &rest {
                let from = removed.partition_point(|&((_, end), _, _)| end < first);
                let near = removed[from..]
                    .iter()
                    .take_while(|&&((start, _), _, _)| start <= last);
                at_markers.extend(near.filter_map(|&(span, marker, head)| {
                    let head = head?;
                    spans::touches(steps_of(LineSide::Head, head), spans::marker_gap(marker))
                        .then_some(span)
                }));
            }
            rest = spans::subtract(&rest, &spans::merge(at_markers));
        }
        if let Some(facts) = context
            .facts
            .get(lines.side, file)
            .filter(|_| !rest.is_empty())
        {
            rest = spans::subtract(&rest, &blank_spans(facts, &rest));
        }
        if !rest.is_empty() {
            missing.insert((lines.side, lines.file.clone()), rest);
        }
    }
    missing
}

/// The blank lines of a file inside `within` (sorted, merged), as spans: a binary search per span.
fn blank_spans(facts: &FileFacts, within: &[Span]) -> Vec<Span> {
    let blank = &facts.blank_lines;
    let mut out = Vec::new();
    for &(first, last) in within {
        let from = blank.partition_point(|&line| line < first);
        let to = from + blank[from..].partition_point(|&line| line <= last);
        let runs = crate::lines::ranges(&blank[from..to]);
        out.extend(runs.into_iter().map(|r| (r.start_line, r.end_line)));
    }
    out
}

/// The accepted flow: trimmed ranges, server step ids, derived graph, covered lines, move facts, warnings.
fn verified(
    output: &FlowAnalysisOutput,
    context: FlowContext<'_>,
    changes: &Changes<'_>,
    confirmed: Vec<Option<ConfirmedMove>>,
) -> VerifiedFlow {
    let flow_id = &context.planned.id;
    let step_ids: Vec<StepId> = (1u32..)
        .take(output.steps.len())
        .map(|number| StepId::of(flow_id, number))
        .collect();
    let server_ids: HashMap<&str, &StepId> = output
        .steps
        .iter()
        .zip(&step_ids)
        .map(|(step, id)| (step.id.as_str(), id))
        .collect();
    let nodes = output
        .steps
        .iter()
        .zip(&step_ids)
        .zip(1u32..)
        .map(|((step, id), number)| GraphNode {
            step_id: id.clone(),
            parent_step_id: step
                .parent_step
                .as_deref()
                .and_then(|parent| server_ids.get(parent).map(|id| (*id).clone())),
            number,
            kind: step.kind.into(),
            label: step.title.clone(),
        })
        .collect();
    let edges = output
        .edges
        .iter()
        .filter_map(|edge| {
            Some(GraphEdge {
                from: (*server_ids.get(edge.from_step_id.as_str())?).clone(),
                to: (*server_ids.get(edge.to_step_id.as_str())?).clone(),
                label: edge.label.clone(),
            })
        })
        .collect();
    let facts = confirmed
        .into_iter()
        .zip(&step_ids)
        .filter_map(|(confirmed, id)| Some((id.clone(), confirmed?.fact)))
        .collect();
    let mut trimmed_output = output.clone();
    for step in &mut trimmed_output.steps {
        (step.start_line, step.end_line) = trimmed(step, context, changes);
    }
    VerifiedFlow {
        flow_id: flow_id.clone(),
        output: trimmed_output,
        step_ids,
        graph: FlowGraph { nodes, edges },
        covered: context
            .plan
            .flow_lines
            .get(flow_id)
            .cloned()
            .unwrap_or_default(),
        moves: facts,
        warnings: wording::flow(output),
    }
}

/// The step range without blank edge lines; changed lines, annotated lines and deletion markers stay inside (a
/// marker after line m stays inside while the range starts at or before m + 1 and ends at or after m). Binary
/// searches over the blank runs, changed spans and markers: O(log + annotations) per step.
fn trimmed(step: &AgentStep, context: FlowContext<'_>, changes: &Changes<'_>) -> (u32, u32) {
    let (start, end) = (step.start_line, step.end_line);
    let Some(facts) = context.facts.get(step.side, &step.file) else {
        return (start, end);
    };
    let blank = &facts.blank_lines;
    let changed = changes.lines(step.side, &step.file);
    let markers = match step.side {
        LineSide::Head => changes.markers(&step.file),
        LineSide::Base => &[],
    };
    let annotations = || {
        step.annotations
            .iter()
            .filter(|a| a.start_line <= a.end_line)
            .map(|a| (a.start_line, a.end_line))
    };
    let mut first = start;
    if facts.is_blank(start) {
        first = blank_run(blank, start).1.saturating_add(1).min(end);
        let next_changed = changed.partition_point(|&(_, last)| last < start);
        if let Some(&(changed_first, _)) = changed.get(next_changed) {
            first = first.min(changed_first.max(start));
        }
        for (a_first, _) in annotations().filter(|&(_, a_last)| a_last >= start) {
            first = first.min(a_first.max(start));
        }
        let next_marker = markers.partition_point(|&marker| marker.saturating_add(1) < start);
        if let Some(&marker) = markers.get(next_marker) {
            first = first.min(marker.saturating_add(1));
        }
    }
    let mut last = end;
    if first < end && facts.is_blank(end) {
        last = blank_run(blank, end).0.saturating_sub(1).max(first);
        let before = changed.partition_point(|&(changed_first, _)| changed_first <= end);
        if let Some(&(_, changed_last)) = before.checked_sub(1).and_then(|i| changed.get(i)) {
            last = last.max(changed_last.min(end));
        }
        for (_, a_last) in annotations().filter(|&(a_first, _)| a_first <= end) {
            last = last.max(a_last.min(end));
        }
        let before = markers.partition_point(|&marker| marker <= end);
        if let Some(&marker) = before.checked_sub(1).and_then(|i| markers.get(i)) {
            last = last.max(marker);
        }
    }
    (first, last)
}

/// The run of consecutive blank lines around the blank `line`: `blank[j] - j` is non-decreasing and constant
/// along a run, so both ends are binary searches.
fn blank_run(blank: &[u32], line: u32) -> Span {
    let index = blank.partition_point(|&b| b < line);
    let key = |j: usize| i64::from(blank[j]) - i64::try_from(j).unwrap_or(i64::MAX);
    let target = key(index);
    let (mut low, mut high) = (index, blank.len());
    while low < high {
        let middle = low + (high - low) / 2;
        if key(middle) == target {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let run_last = blank[low - 1];
    let (mut low, mut high) = (0, index);
    while low < high {
        let middle = low + (high - low) / 2;
        if key(middle) < target {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    (blank[low], run_last)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use contracts::agent::analyse_flow::{
        AgentAnnotation, AgentEdge, AgentImpactRef, AgentIncidental, AgentPatternRepetition,
        AgentPatternSite, AgentThreadStatus, Assessment, FlowIntroduction, MovedFrom,
    };
    use contracts::agent::plan::{HunkSelection, PlannedFlow};
    use contracts::api::tour::{FlowGroup, MoveFact};
    use contracts::common::{
        Blocking, Classification, Evidence, FileRange, FileRanges, Flag, FlagLevel, LineRange,
        NodeKind, Origin, ProvenanceBadge, RiskBand, ThreadLlmStatus,
    };
    use contracts::ids::{FlowId, HunkId};

    use super::*;
    use crate::diff::{DiffIndex, FileDiff, FileStatus, Hunk, LineSpan};
    use crate::moves::{AlignedRun, MovedBlock, MovesReport};
    use crate::verify::{FileFacts, LineFacts, VerifiedPlan, VerifyIssue};

    fn hunk(id: &str, base: (u32, u32), head: (u32, u32)) -> Hunk {
        let base = LineSpan {
            start: base.0,
            len: base.1,
        };
        let head = LineSpan {
            start: head.0,
            len: head.1,
        };
        Hunk {
            id: HunkId(id.to_owned()),
            base,
            head,
            added: (head.start..head.start + head.len).collect(),
            removed: (base.start..base.start + base.len).collect(),
        }
    }

    /// `src/a.rs`: base 10-11 → head 10-12 (marker after head 9); `src/gone.rs` deleted (base 1-5).
    fn files() -> Vec<FileDiff> {
        vec![
            FileDiff {
                path: "src/a.rs".to_owned(),
                old_path: None,
                status: FileStatus::Modified,
                binary: false,
                hunks: vec![hunk("h1", (10, 2), (10, 3))],
            },
            FileDiff {
                path: "src/gone.rs".to_owned(),
                old_path: None,
                status: FileStatus::Deleted,
                binary: false,
                hunks: vec![hunk("h2", (1, 5), (0, 0))],
            },
        ]
    }

    fn facts() -> LineFacts {
        let mut facts = LineFacts::default();
        let mut add = |side, path: &str, line_count, blank_lines: &[u32]| {
            let blank_lines = blank_lines.to_vec();
            facts.insert(
                side,
                path,
                FileFacts {
                    line_count,
                    blank_lines,
                },
            );
        };
        add(LineSide::Head, "src/a.rs", 40, &[8, 13, 14]);
        add(LineSide::Base, "src/a.rs", 39, &[]);
        add(LineSide::Base, "src/gone.rs", 5, &[5]);
        add(LineSide::Head, "src/caller.rs", 50, &[]);
        add(LineSide::Base, "src/old.rs", 30, &[]);
        facts
    }

    fn ranges(file: &str, side: LineSide, start_line: u32, end_line: u32) -> FileRanges {
        FileRanges {
            file: file.to_owned(),
            side,
            ranges: vec![LineRange {
                start_line,
                end_line,
            }],
        }
    }

    fn planned() -> PlannedFlow {
        let whole = |id: &str| HunkSelection {
            hunk_id: HunkId(id.to_owned()),
            head_start: None,
            head_end: None,
        };
        PlannedFlow {
            id: FlowId("f1".to_owned()),
            title: "Retry on timeout".to_owned(),
            classification: Classification::Behavioural,
            importance_rank: 1,
            intent: "Retry.".to_owned(),
            hunks: vec![whole("h1"), whole("h2")],
            depends_on: Vec::new(),
        }
    }

    fn verified_plan() -> VerifiedPlan {
        let lines = vec![
            ranges("src/a.rs", LineSide::Head, 10, 12),
            ranges("src/a.rs", LineSide::Base, 10, 11),
            ranges("src/gone.rs", LineSide::Base, 1, 5),
        ];
        VerifiedPlan {
            output: contracts::agent::plan::PlanOutput {
                flows: vec![planned()],
                unassigned: Vec::new(),
                crate_notes: None,
            },
            flow_lines: BTreeMap::from([(FlowId("f1".to_owned()), lines)]),
            unassigned: Vec::new(),
        }
    }

    fn evidence(file: &str, side: LineSide, line: u32) -> Evidence {
        Evidence {
            file: file.to_owned(),
            side,
            line,
        }
    }

    fn annotation(
        kind: AnnotationType,
        basis: Basis,
        lines: (u32, u32),
        evidence: Vec<Evidence>,
    ) -> AgentAnnotation {
        AgentAnnotation {
            kind,
            basis,
            start_line: lines.0,
            end_line: lines.1,
            was: if kind == AnnotationType::Behaviour {
                "Sent once."
            } else {
                ""
            }
            .to_owned(),
            is: if kind == AnnotationType::Behaviour {
                "Retried."
            } else {
                ""
            }
            .to_owned(),
            text: (kind != AnnotationType::Behaviour).then(|| {
                if kind == AnnotationType::Flag {
                    "Potential double send:"
                } else {
                    "A retry may send it twice."
                }
                .to_owned()
            }),
            evidence,
            flag: (kind == AnnotationType::Flag).then(|| Flag {
                level: FlagLevel::Yellow,
                scenario: vec![
                    "The node accepts the request; its reply arrives late.".to_owned(),
                    "The client sends it again.".to_owned(),
                ],
                not_checked: "Not reproduced against a node.".to_owned(),
            }),
        }
    }

    fn step(
        id: &str,
        file: &str,
        side: LineSide,
        lines: (u32, u32),
        kind: FragmentKind,
    ) -> AgentStep {
        AgentStep {
            id: id.to_owned(),
            parent_step: None,
            title: format!("Step {id}"),
            file: file.to_owned(),
            side,
            start_line: lines.0,
            end_line: lines.1,
            symbol: None,
            kind,
            moved_from: None,
            called_by: "caller".to_owned(),
            decides: "whether to retry".to_owned(),
            next: "send".to_owned(),
            why: "timeouts".to_owned(),
            annotations: Vec::new(),
            assessment: Some(Assessment {
                headline: Some("A response may take longer.".to_owned()),
                risk: RiskBand::Low,
                reason: "The wait is bounded to one request.".to_owned(),
                basis_note: Some("Read: the caller and retry.".to_owned()),
                not_checked: Some("Runtime timing.".to_owned()),
                origin: Some(Origin::Introduced),
                blocking: Some(Blocking::NoActionProposed),
                smallest_correction: None,
            }),
        }
    }

    fn edge(from: &str, to: &str) -> AgentEdge {
        AgentEdge {
            from_step_id: from.to_owned(),
            to_step_id: to.to_owned(),
            label: None,
        }
    }

    /// A flow every rule accepts.
    fn output() -> FlowAnalysisOutput {
        let mut caller = step(
            "s1",
            "src/caller.rs",
            LineSide::Head,
            (40, 45),
            FragmentKind::Context,
        );
        caller.annotations.push(annotation(
            AnnotationType::Consequence,
            Basis::Fact,
            (41, 42),
            vec![evidence("src/caller.rs", LineSide::Head, 41)],
        ));
        let mut changed = step(
            "s2",
            "src/a.rs",
            LineSide::Head,
            (8, 14),
            FragmentKind::Modified,
        );
        changed.annotations.push(annotation(
            AnnotationType::Behaviour,
            Basis::Fact,
            (10, 12),
            vec![evidence("src/a.rs", LineSide::Base, 10)],
        ));
        changed.assessment = Some(Assessment {
            headline: Some("Payments may be sent twice.".to_owned()),
            risk: RiskBand::High,
            reason: "Retries are not idempotent.".to_owned(),
            basis_note: Some("Read: 2 files.".to_owned()),
            not_checked: Some("The node's deduplication.".to_owned()),
            origin: Some(Origin::Introduced),
            blocking: Some(Blocking::BlocksThisPr),
            smallest_correction: Some("Deduplicate retries by request id.".to_owned()),
        });
        let removed = step(
            "s3",
            "src/gone.rs",
            LineSide::Base,
            (1, 4),
            FragmentKind::DeletedSite,
        );
        FlowAnalysisOutput {
            flow_id: FlowId("f1".to_owned()),
            introduction: FlowIntroduction {
                problem_before: "Timeouts failed payments.".to_owned(),
                change: "Retry on timeout.".to_owned(),
                example_before_after: "Before: error; after: retried.".to_owned(),
            },
            steps: vec![caller, changed, removed],
            edges: vec![edge("s1", "s2"), edge("s2", "s3")],
            impact_refs: vec![AgentImpactRef {
                step_id: "s2".to_owned(),
                file: "src/caller.rs".to_owned(),
                start_line: 1,
                end_line: 3,
                symbol: None,
                reason: "Calls send.".to_owned(),
                basis: Basis::Inference,
            }],
            pattern_repetitions: vec![AgentPatternRepetition {
                description: "Same retry wrapper.".to_owned(),
                explained_in_step_id: "s2".to_owned(),
                sites: vec![AgentPatternSite {
                    file: "src/caller.rs".to_owned(),
                    side: LineSide::Head,
                    start_line: 44,
                    end_line: 45,
                }],
            }],
            thread_statuses: vec![AgentThreadStatus {
                thread_alias: "t1".to_owned(),
                status: ThreadLlmStatus::StillValid,
                reason: "Still retries every method.".to_owned(),
            }],
            incidentals: Vec::new(),
        }
    }

    fn incidental(file: &str, side: LineSide, lines: (u32, u32), text: &str) -> AgentIncidental {
        AgentIncidental {
            file: file.to_owned(),
            side,
            start_line: lines.0,
            end_line: lines.1,
            text: text.to_owned(),
        }
    }

    /// `output()` with the removed file's step replaced by an incidental change over its lines.
    fn with_incidental() -> FlowAnalysisOutput {
        let mut output = output();
        output.steps.pop();
        output.edges.pop();
        let text = "Deletes the unused helper module.";
        output.incidentals = vec![incidental("src/gone.rs", LineSide::Base, (1, 4), text)];
        output
    }

    struct Setup {
        files: Vec<FileDiff>,
        facts: LineFacts,
        plan: VerifiedPlan,
        planned: PlannedFlow,
        moves: MovesReport,
        aliases: Vec<String>,
    }

    impl Setup {
        fn new() -> Self {
            Self {
                files: files(),
                facts: facts(),
                plan: verified_plan(),
                planned: planned(),
                moves: MovesReport::default(),
                aliases: vec!["t1".to_owned()],
            }
        }

        fn run(&self, output: &FlowAnalysisOutput) -> Result<VerifiedFlow, Vec<VerifyIssue>> {
            let diff = DiffIndex::new(&self.files).expect("index");
            let context = FlowContext {
                planned: &self.planned,
                plan: &self.plan,
                facts: &self.facts,
                diff: &diff,
                moves: &self.moves,
                thread_aliases: &self.aliases,
            };
            match flow(output, context) {
                Ok(verified) => Ok(verified),
                Err(VerifyError::Rejected(issues)) => Err(issues),
                Err(other) => panic!("{other:?}"),
            }
        }

        fn issues(&self, output: &FlowAnalysisOutput) -> Vec<VerifyIssue> {
            self.run(output).expect_err("rejected")
        }
    }

    fn kinds(issues: &[VerifyIssue]) -> Vec<VerifyIssueKind> {
        issues.iter().map(|issue| issue.kind).collect()
    }

    #[test]
    fn step_parents_must_precede_children_and_project_to_stable_step_ids() {
        let setup = Setup::new();
        let mut document = output();
        document.steps[1].parent_step = Some("s1".into());
        document.steps[2].parent_step = Some("s2".into());
        let verified = setup.run(&document).unwrap();
        assert_eq!(verified.graph.nodes[0].parent_step_id, None);
        assert_eq!(
            verified.graph.nodes[1].parent_step_id.as_ref(),
            Some(&verified.step_ids[0])
        );
        assert_eq!(
            verified.graph.nodes[2].parent_step_id.as_ref(),
            Some(&verified.step_ids[1])
        );
        assert_eq!(verified.graph.edges[1].from, verified.step_ids[1]);
        assert_eq!(verified.graph.edges[1].to, verified.step_ids[2]);

        for parent in ["missing", "s2", "s3"] {
            document.steps[1].parent_step = Some(parent.into());
            assert_eq!(
                kinds(&setup.issues(&document)),
                [VerifyIssueKind::UnknownReference]
            );
        }
    }

    fn flagged(level: FlagLevel) -> FlowAnalysisOutput {
        let mut output = output();
        let mut flag = annotation(
            AnnotationType::Flag,
            Basis::Inference,
            (10, 12),
            vec![evidence("src/a.rs", LineSide::Head, 10)],
        );
        if let Some(details) = flag.flag.as_mut() {
            details.level = level;
        }
        output.steps[1].annotations.push(flag);
        output
    }

    fn flag_of(output: &mut FlowAnalysisOutput) -> (&mut Option<String>, &mut Flag) {
        let note = output.steps[1].annotations.last_mut().unwrap();
        (&mut note.text, note.flag.as_mut().unwrap())
    }

    #[test]
    fn a_flag_states_a_red_or_yellow_potential_risk_with_a_scenario() {
        assert!(Setup::new().run(&flagged(FlagLevel::Red)).is_ok());
        let mut polish = flagged(FlagLevel::Yellow);
        *flag_of(&mut polish).0 = Some("Potencjalny wyścig między odczytem a zapisem:".to_owned());
        assert!(Setup::new().run(&polish).is_ok());
        type Mutation = (&'static str, fn(&mut Option<String>, &mut Flag));
        let mutations: [Mutation; 12] = [
            ("unknown level", |_, flag| flag.level = FlagLevel::Unknown),
            ("question title", |text, _| {
                *text = Some("Can it be sent twice?".to_owned());
            }),
            ("long title", |text, _| {
                *text = Some(format!("Potential {}", "x".repeat(MAX_FLAG_TITLE_CHARS)));
            }),
            ("prefix only", |text, _| {
                *text = Some("Potential :".to_owned())
            }),
            ("short step", |_, flag| {
                flag.scenario[1] = "B sends.".to_owned()
            }),
            ("one step", |_, flag| flag.scenario.truncate(1)),
            ("eight steps", |_, flag| {
                flag.scenario = vec!["The client sends again.".to_owned(); 8];
            }),
            ("blank step", |_, flag| flag.scenario[1] = " ".to_owned()),
            ("long step", |_, flag| {
                flag.scenario[0] = "x".repeat(MAX_FLAG_LINE_CHARS + 1);
            }),
            ("two-line step", |_, flag| {
                flag.scenario[0] = "A reads.\nB writes.".to_owned();
            }),
            ("blank not_checked", |_, flag| flag.not_checked.clear()),
            ("two-line not_checked", |_, flag| {
                flag.not_checked = "Not run.\nNot read.".to_owned();
            }),
        ];
        for (name, mutate) in mutations {
            let mut output = flagged(FlagLevel::Yellow);
            let (text, flag) = flag_of(&mut output);
            mutate(text, flag);
            let issues = Setup::new().issues(&output);
            assert_eq!(
                kinds(&issues),
                [VerifyIssueKind::FlagInvalid],
                "{name}: {issues:#?}"
            );
            assert!(
                issues[0]
                    .message
                    .starts_with("steps[1] \"s2\".annotations[1]."),
                "{name}: {}",
                issues[0].message
            );
        }
        let mut linked = flagged(FlagLevel::Yellow);
        flag_of(&mut linked).1.scenario[0] = "See [the docs](https://example.com).".to_owned();
        assert_eq!(
            kinds(&Setup::new().issues(&linked)),
            [VerifyIssueKind::MarkupOrLink]
        );
        // Bare code reads as markup; the message says how to write it.
        let mut code = flagged(FlagLevel::Yellow);
        flag_of(&mut code).1.scenario[0] = "The reply is decoded into a Vec<u8> twice.".to_owned();
        let issues = Setup::new().issues(&code);
        assert_eq!(kinds(&issues), [VerifyIssueKind::MarkupOrLink]);
        assert!(issues[0].message.contains("backticks"), "{issues:#?}");
        flag_of(&mut code).1.scenario[0] =
            "The reply is decoded into a `Vec<u8>` twice.".to_owned();
        assert!(Setup::new().run(&code).is_ok());
    }

    #[test]
    fn only_a_flag_carries_a_level_and_scenario() {
        let mut output = flagged(FlagLevel::Yellow);
        output.steps[1].annotations.last_mut().unwrap().kind = AnnotationType::Note;
        assert_eq!(
            kinds(&Setup::new().issues(&output)),
            [VerifyIssueKind::RemarkMismatch]
        );
    }

    #[test]
    fn a_flag_stored_before_levels_is_read_as_it_was_accepted() {
        let mut output = flagged(FlagLevel::Yellow);
        let stored = output.steps[1].annotations.last_mut().unwrap();
        stored.flag = None;
        stored.text = Some("Can it be sent twice?".to_owned());
        assert!(Setup::new().run(&output).is_ok());
    }

    #[test]
    fn a_step_with_a_red_flag_is_not_rated_low() {
        let mut output = flagged(FlagLevel::Red);
        let assessment = output.steps[1].assessment.as_mut().unwrap();
        assessment.risk = RiskBand::Low;
        assert_eq!(
            kinds(&Setup::new().issues(&output)),
            [VerifyIssueKind::RedFlagOnLowStep]
        );
        let mut yellow = flagged(FlagLevel::Yellow);
        yellow.steps[1].assessment.as_mut().unwrap().risk = RiskBand::Low;
        assert!(Setup::new().run(&yellow).is_ok());
    }

    #[test]
    fn a_step_raises_at_most_five_flags() {
        let mut output = flagged(FlagLevel::Yellow);
        let flag = output.steps[1].annotations.last().unwrap().clone();
        output.steps[1]
            .annotations
            .extend(vec![flag; MAX_FLAGS_PER_STEP - 1]);
        assert!(Setup::new().run(&output).is_ok());
        let flag = output.steps[1].annotations.last().unwrap().clone();
        output.steps[1].annotations.push(flag);
        let issues = Setup::new().issues(&output);
        assert_eq!(kinds(&issues), [VerifyIssueKind::FlagInvalid]);
        assert!(issues[0].message.contains("6 flags"), "{issues:#?}");
    }

    #[test]
    fn real_flows_with_silent_assessments_are_rejected() {
        for source in [
            include_str!("../../../../fixtures/real-regressions/det-1169-flow.json"),
            include_str!("../../../../fixtures/real-regressions/td-1578-flow.json"),
        ] {
            let output: FlowAnalysisOutput = serde_json::from_str(source).unwrap();
            let mut setup = Setup::new();
            // Isolate assessment validation: locations are in bounds, with no planned diff to cover.
            setup.files.clear();
            setup.plan.flow_lines.clear();
            setup.aliases.clear();
            for (side, path) in super::super::flow_files(&output, &[]) {
                setup.facts.insert(
                    side,
                    &path,
                    FileFacts {
                        line_count: 2000,
                        blank_lines: vec![],
                    },
                );
            }
            let issues = setup.issues(&output);
            assert_eq!(issues.len(), output.steps.len());
            assert!(
                issues
                    .iter()
                    .all(|issue| issue.kind.code() == "assessment_missing"),
                "{issues:?}"
            );
        }
    }

    #[test]
    fn an_empty_flow_cannot_lose_its_rating_silently() {
        let mut output = output();
        output.steps.clear();
        assert!(
            Setup::new()
                .issues(&output)
                .iter()
                .any(|issue| issue.kind == VerifyIssueKind::AssessmentMissing)
        );
    }

    #[test]
    fn concise_low_assessment_is_valid_but_higher_bands_need_details() {
        let mut output = output();
        let concise =
            serde_json::json!({"risk":"low", "reason":"The wait remains bounded to one request."});
        output.steps[1].assessment =
            Some(serde_json::from_value(concise).expect("concise assessment"));
        assert!(Setup::new().run(&output).is_ok());
        output.steps[1].assessment.as_mut().unwrap().risk = RiskBand::High;
        assert!(!Setup::new().issues(&output).is_empty());
    }

    #[test]
    fn every_step_is_rated_without_inventing_an_action_for_low_risk() {
        let output = output();
        assert!(output.steps.iter().all(|step| step.assessment.is_some()));
        assert!(Setup::new().run(&output).is_ok());
        let mut missing = output;
        missing.steps[0].assessment = None;
        assert_eq!(
            kinds(&Setup::new().issues(&missing)),
            [VerifyIssueKind::AssessmentMissing]
        );
    }

    #[test]
    fn remarks_do_not_need_copied_behaviour() {
        let mut output = output();
        for kind in [
            AnnotationType::Note,
            AnnotationType::Flag,
            AnnotationType::Consequence,
        ] {
            let note = &mut output.steps[0].annotations[0];
            note.kind = kind;
            note.flag = annotation(kind, Basis::Inference, (41, 42), Vec::new()).flag;
            note.text = annotation(kind, Basis::Inference, (41, 42), Vec::new()).text;
            note.was.clear();
            note.is.clear();
            assert!(Setup::new().run(&output).is_ok(), "{kind:?}");
        }
    }

    #[test]
    fn remarks_reject_copied_behaviour() {
        let mut output = output();
        output.steps[0].annotations[0].was = "Sent once.".to_owned();
        output.steps[0].annotations[0].is = "Retried.".to_owned();
        let issues = Setup::new().issues(&output);
        assert_eq!(kinds(&issues), [VerifyIssueKind::RemarkMismatch]);
    }

    #[test]
    fn reviewer_text_rejects_agent_capability_excuses() {
        for text in [
            "The severity skill was unavailable; the band reflects the component-wide availability effect.",
            "I could not load the required instructions.",
            "As an AI, I cannot inspect this.",
        ] {
            let mut output = output();
            output.steps[1].assessment.as_mut().unwrap().basis_note = Some(text.to_owned());
            assert_eq!(
                kinds(&Setup::new().issues(&output)),
                [VerifyIssueKind::AgentLimitation],
                "{text}"
            );
        }
    }

    #[test]
    fn assessment_requires_a_correction_or_concrete_question() {
        for blocking in [Blocking::BlocksThisPr, Blocking::FollowUp] {
            for correction in [None, Some("none given"), Some("N/A"), Some("Brak.")] {
                let mut output = output();
                let assessment = output.steps[1].assessment.as_mut().unwrap();
                assessment.origin = Some(Origin::PreExisting);
                assessment.blocking = Some(blocking);
                assessment.smallest_correction = correction.map(str::to_owned);
                assert_eq!(
                    kinds(&Setup::new().issues(&output)),
                    [VerifyIssueKind::AssessmentActionMissing]
                );
            }
        }
    }

    #[test]
    fn non_low_risk_can_raise_an_evidenced_flag_without_prescribing_a_fix() {
        let mut output = output();
        output.steps[1]
            .assessment
            .as_mut()
            .unwrap()
            .smallest_correction = None;
        output.steps[1].annotations.push(annotation(
            AnnotationType::Flag,
            Basis::Inference,
            (10, 12),
            vec![evidence("src/a.rs", LineSide::Head, 10)],
        ));
        assert!(Setup::new().run(&output).is_ok());
        output.steps[1].assessment.as_mut().unwrap().blocking = Some(Blocking::FollowUp);
        assert_eq!(
            kinds(&Setup::new().issues(&output)),
            [VerifyIssueKind::AssessmentActionMissing]
        );
        output.steps[1]
            .assessment
            .as_mut()
            .unwrap()
            .smallest_correction =
            Some("In a separate change, deduplicate retries by request id.".to_owned());
        assert!(Setup::new().run(&output).is_ok());
    }

    #[test]
    fn behaviour_still_requires_both_before_and_after_facts() {
        let mut output = output();
        output.steps[1].annotations[0].was.clear();
        assert_eq!(
            kinds(&Setup::new().issues(&output)),
            [VerifyIssueKind::BehaviourMissing]
        );
        output.steps[1].annotations[0].was = "Sent once.".to_owned();
        output.steps[1].annotations[0].is.clear();
        assert_eq!(
            kinds(&Setup::new().issues(&output)),
            [VerifyIssueKind::BehaviourMissing]
        );
    }

    #[test]
    fn verify_accepts_a_consistent_flow_and_derives_ids_graph_and_trimmed_ranges() {
        let setup = Setup::new();
        let verified = setup.run(&output()).expect("accepted");
        let ids: Vec<&str> = verified.step_ids.iter().map(|id| id.0.as_str()).collect();
        assert_eq!(ids, ["f1.1", "f1.2", "f1.3"]);
        let nodes: Vec<(&str, u32, NodeKind, &str)> = verified
            .graph
            .nodes
            .iter()
            .map(|n| (n.step_id.0.as_str(), n.number, n.kind, n.label.as_str()))
            .collect();
        assert_eq!(
            nodes,
            [
                ("f1.1", 1, NodeKind::Unchanged, "Step s1"),
                ("f1.2", 2, NodeKind::Changed, "Step s2"),
                ("f1.3", 3, NodeKind::Changed, "Step s3"),
            ],
            "one node per step"
        );
        let edges: Vec<(&str, &str)> = verified
            .graph
            .edges
            .iter()
            .map(|e| (e.from.0.as_str(), e.to.0.as_str()))
            .collect();
        assert_eq!(edges, [("f1.1", "f1.2"), ("f1.2", "f1.3")]);
        let s2 = &verified.output.steps[1];
        assert_eq!(
            (s2.start_line, s2.end_line),
            (9, 12),
            "blank 8 trimmed but the marker after 9 stays inside; blank 13-14 trimmed"
        );
        assert_eq!(
            verified.covered,
            setup.plan.flow_lines[&FlowId("f1".to_owned())]
        );
        assert!(verified.moves.is_empty() && verified.warnings.is_empty());
        assert_eq!(
            FlowGroup::from(setup.planned.classification),
            FlowGroup::Behaviour
        );
    }

    #[test]
    fn verify_rejects_path_outside_pinned_tree() {
        let mut output = output();
        output.steps[0].file = "../../etc/passwd".to_owned();
        output.steps[1].annotations[0]
            .evidence
            .push(evidence("/etc/passwd", LineSide::Head, 1));
        output.impact_refs[0].file = "src/not_in_head.rs".to_owned();
        output.pattern_repetitions[0].sites[0].side = LineSide::Base;
        let issues = Setup::new().issues(&output);
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::UnknownFile; 4],
            "{issues:#?}"
        );
        assert_eq!(
            issues[0].message,
            "steps[0] \"s1\": ../../etc/passwd is not a file of the head commit"
        );
    }

    #[test]
    fn verify_rejects_out_of_range_lines() {
        let mut output = output();
        output.steps[0].end_line = 51;
        output.steps[1].annotations[0].end_line = 15;
        output.steps[1].annotations[0].evidence[0].line = 0;
        output.impact_refs[0].start_line = 4;
        output.pattern_repetitions[0].sites[0].end_line = 99;
        let issues = Setup::new().issues(&output);
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::LineOutOfRange; 5],
            "{issues:#?}"
        );
        assert_eq!(
            issues[0].message,
            "steps[0] \"s1\": lines 40-51 are not lines of src/caller.rs on head (1-50)"
        );
        assert_eq!(
            issues[1].message,
            "steps[1] \"s2\".annotations[0]: lines 10-15 are outside the step's lines 8-14"
        );
    }

    #[test]
    fn verify_rejects_facts_without_evidence_and_annotation_shape_errors() {
        let mut output = output();
        let notes = &mut output.steps[1].annotations;
        notes[0].evidence.clear();
        notes[0].text = Some("A behaviour remark.".to_owned());
        notes.push(annotation(
            AnnotationType::Note,
            Basis::Inference,
            (10, 10),
            Vec::new(),
        ));
        notes[1].text = Some("  ".to_owned());
        notes[1].is = String::new();
        let issues = Setup::new().issues(&output);
        assert_eq!(
            kinds(&issues),
            [
                VerifyIssueKind::RemarkMismatch,
                VerifyIssueKind::FactWithoutEvidence,
                VerifyIssueKind::RemarkMismatch,
            ],
            "{issues:#?}"
        );
    }

    #[test]
    fn verify_rejects_empty_required_texts() {
        let mut output = output();
        output.introduction.change = " ".to_owned();
        output.steps[0].why = String::new();
        if let Some(assessment) = output.steps[1].assessment.as_mut() {
            assessment.reason = String::new();
            assessment.risk = RiskBand::Low;
            assessment.smallest_correction = Some(String::new());
        }
        output.thread_statuses[0].reason = String::new();
        let issues = Setup::new().issues(&output);
        let messages: Vec<&str> = issues.iter().map(|i| i.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "introduction.change is empty",
                "steps[0] \"s1\".why is empty",
                "steps[1] \"s2\".assessment.reason is empty",
                "steps[1] \"s2\".assessment.smallest_correction is empty",
                "thread_statuses[0].reason is empty",
            ]
        );
        assert!(issues.iter().all(|i| i.kind == VerifyIssueKind::EmptyText));
    }

    #[test]
    fn verify_rejects_dangling_edges_and_unmapped_nodes() {
        let mut output = output();
        output.edges.push(edge("s3", "s9"));
        output.edges.push(edge("", "s1"));
        output.impact_refs[0].step_id = "s7".to_owned();
        output.pattern_repetitions[0].explained_in_step_id = "x".to_owned();
        let mut twin = output.steps[0].clone();
        twin.annotations.clear();
        output.steps.push(twin);
        let issues = Setup::new().issues(&output);
        assert_eq!(
            kinds(&issues),
            [
                VerifyIssueKind::DuplicateId,
                VerifyIssueKind::DanglingEdge,
                VerifyIssueKind::DanglingEdge,
                VerifyIssueKind::UnknownReference,
                VerifyIssueKind::UnknownReference,
            ],
            "{issues:#?}"
        );
        assert_eq!(
            issues[1].message,
            "edges[2]: s9 is not a step id of this output"
        );
    }

    #[test]
    fn incidental_changes_cover_their_lines_without_a_step() {
        let output = with_incidental();
        let verified = Setup::new().run(&output).expect("accepted");
        assert_eq!(verified.output.incidentals, output.incidentals);
        assert_eq!(verified.step_ids.len(), 2);
        assert!(
            verified
                .covered
                .contains(&ranges("src/gone.rs", LineSide::Base, 1, 5))
        );
        // Without it the deleted lines are uncovered.
        let mut bare = output.clone();
        bare.incidentals.clear();
        assert_eq!(
            kinds(&Setup::new().issues(&bare)),
            [VerifyIssueKind::ChangedLineUncovered]
        );
    }

    #[test]
    fn incidental_changes_stay_inside_the_flow_and_off_its_steps() {
        let cases = [
            // Unchanged lines only: nothing of this flow.
            (
                incidental("src/a.rs", LineSide::Head, (30, 31), "Renames a helper."),
                VerifyIssueKind::IncidentalOutsideFlow,
            ),
            // Inside step s2 (8-14): a line has one owner.
            (
                incidental("src/a.rs", LineSide::Head, (12, 12), "Makes `send` public."),
                VerifyIssueKind::IncidentalOverlapsStep,
            ),
            (
                incidental("src/a.rs", LineSide::Head, (41, 41), "Past the end."),
                VerifyIssueKind::LineOutOfRange,
            ),
        ];
        for (extra, kind) in cases {
            let mut output = with_incidental();
            output.incidentals.push(extra.clone());
            let issues = Setup::new().issues(&output);
            assert_eq!(kinds(&issues), [kind], "{extra:?}: {issues:#?}");
            assert!(
                issues[0].message.starts_with("incidentals[1]"),
                "{issues:#?}"
            );
        }
        let mut empty = with_incidental();
        empty.incidentals[0].text = " ".to_owned();
        assert_eq!(
            kinds(&Setup::new().issues(&empty)),
            [VerifyIssueKind::EmptyText]
        );
        // Incidentals alone are no flow: the steps carry its rating.
        let mut only = with_incidental();
        only.steps.clear();
        only.edges.clear();
        only.impact_refs.clear();
        only.pattern_repetitions.clear();
        only.incidentals
            .push(incidental("src/a.rs", LineSide::Head, (10, 12), "Retries."));
        only.incidentals
            .push(incidental("src/a.rs", LineSide::Base, (10, 11), "Retries."));
        let issues = Setup::new().issues(&only);
        assert!(
            kinds(&issues).contains(&VerifyIssueKind::AssessmentMissing),
            "{issues:#?}"
        );
    }

    /// Removed lines at a deletion marker inside a head step belong to that step; an incidental change on the same
    /// removed lines gives them two owners (the Tour's step and Files' incidental row).
    #[test]
    fn incidental_changes_on_removed_lines_of_a_head_step_are_refused() {
        let mut output = with_incidental();
        output.incidentals.push(incidental(
            "src/a.rs",
            LineSide::Base,
            (10, 11),
            "Renames the retry helper.",
        ));
        assert_eq!(
            kinds(&Setup::new().issues(&output)),
            [VerifyIssueKind::IncidentalOverlapsStep]
        );
    }

    /// The messages of `IncidentalTooLarge` issues.
    fn too_large(issues: &[VerifyIssue]) -> Vec<String> {
        issues
            .iter()
            .filter(|issue| issue.kind == VerifyIssueKind::IncidentalTooLarge)
            .map(|issue| issue.message.clone())
            .collect()
    }

    #[test]
    fn incidental_changes_are_small_and_said_in_one_short_sentence() {
        let setup = setup_with_deleted_lines(16);
        let mut output = with_incidental();
        output.incidentals[0].end_line = 15;
        assert_eq!(
            too_large(&setup.issues(&output)),
            Vec::<String>::new(),
            "15 changed lines"
        );
        output.incidentals[0].end_line = 16;
        let messages = too_large(&setup.issues(&output));
        assert_eq!(messages.len(), 1, "{messages:#?}");
        assert!(messages[0].contains("16 changed lines"), "{messages:#?}");
        // The sentence: at most 240 characters.
        output.incidentals[0].end_line = 15;
        output.incidentals[0].text = "a".repeat(240);
        assert_eq!(
            too_large(&setup.issues(&output)),
            Vec::<String>::new(),
            "240 characters"
        );
        output.incidentals[0].text.push('b');
        let messages = too_large(&setup.issues(&output));
        assert_eq!(messages.len(), 1, "{messages:#?}");
        assert!(messages[0].contains("241 characters"), "{messages:#?}");
    }

    /// `Setup` whose deleted file `src/gone.rs` has `lines` removed lines, all planned in the flow.
    fn setup_with_deleted_lines(lines: u32) -> Setup {
        let mut setup = Setup::new();
        setup.files[1].hunks = vec![hunk("h2", (1, lines), (0, 0))];
        setup.plan.flow_lines.insert(
            FlowId("f1".to_owned()),
            vec![
                ranges("src/a.rs", LineSide::Head, 10, 12),
                ranges("src/a.rs", LineSide::Base, 10, 11),
                ranges("src/gone.rs", LineSide::Base, 1, lines),
            ],
        );
        setup.facts.insert(
            LineSide::Base,
            "src/gone.rs",
            FileFacts {
                line_count: lines,
                blank_lines: Vec::new(),
            },
        );
        setup
    }

    #[test]
    fn incidental_changes_of_one_flow_stay_apart_and_small_in_total() {
        let gone = |first, last| {
            incidental(
                "src/gone.rs",
                LineSide::Base,
                (first, last),
                "Drops a helper.",
            )
        };
        // Adjacent sections on one file side: one section split to pass its cap.
        let setup = setup_with_deleted_lines(16);
        let mut output = with_incidental();
        output.incidentals = vec![gone(1, 8), gone(9, 16)];
        let issues = setup.issues(&output);
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::IncidentalTooLarge],
            "{issues:#?}"
        );
        assert!(issues[0].message.contains("adjacent"), "{issues:#?}");
        output.incidentals = vec![gone(1, 8), gone(5, 16)];
        assert_eq!(too_large(&setup.issues(&output)).len(), 1, "overlapping");
        // At most 40 changed lines in all incidental changes of the flow (gaps of one line each stay uncovered).
        let setup = setup_with_deleted_lines(47);
        output.incidentals = vec![gone(1, 15), gone(17, 31), gone(33, 42)];
        assert!(too_large(&setup.issues(&output)).is_empty(), "40 lines");
        output.incidentals = vec![gone(1, 15), gone(17, 31), gone(33, 47)];
        let messages = too_large(&setup.issues(&output));
        assert_eq!(messages.len(), 1, "{messages:#?}");
        assert!(messages[0].contains("45 changed lines"), "{messages:#?}");
    }

    #[test]
    fn incidental_text_gets_the_wording_rules() {
        let mut output = with_incidental();
        output.incidentals[0].text = "Removes a verified helper.".to_owned();
        let verified = Setup::new()
            .run(&output)
            .expect("a wording hit is a warning");
        assert!(
            verified
                .warnings
                .iter()
                .any(|warning| warning.location == "incidentals[0].text"),
            "{:?}",
            verified.warnings
        );
        output.incidentals[0].text = "As an AI I only list this change.".to_owned();
        assert_eq!(
            kinds(&Setup::new().issues(&output)),
            [VerifyIssueKind::AgentLimitation]
        );
    }

    #[test]
    fn verify_rejects_changed_lines_outside_every_step() {
        let mut output = output();
        output.steps[1].start_line = 11;
        output.steps[1].annotations[0].start_line = 11;
        output.steps[2].end_line = 2;
        let issues = Setup::new().issues(&output);
        let messages: Vec<&str> = issues.iter().map(|i| i.message.as_str()).collect();
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::ChangedLineUncovered; 3],
            "{issues:#?}"
        );
        assert!(
            messages[0].starts_with("head lines 10 of src/a.rs are changed lines"),
            "{messages:?}"
        );
        assert!(
            messages[1].starts_with("base lines 10-11 of src/a.rs"),
            "the marker after line 9 is outside 11-14: {messages:?}"
        );
        assert!(
            messages[2].starts_with("base lines 3-4 of src/gone.rs"),
            "blank line 5 needs no step: {messages:?}"
        );
    }

    #[test]
    fn verify_rejects_misused_base_side() {
        let mut output = output();
        output.steps[2].kind = FragmentKind::Modified;
        output.steps.push(step(
            "s4",
            "src/a.rs",
            LineSide::Base,
            (11, 13),
            FragmentKind::DeletedSite,
        ));
        let issues = Setup::new().issues(&output);
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::BaseSideMisused; 2],
            "{issues:#?}"
        );
        assert!(
            issues[1]
                .message
                .contains("base lines 12-13 of src/a.rs were not removed")
        );
    }

    #[test]
    fn move_claims_are_checked_against_deterministic_moves() {
        let mut setup = Setup::new();
        let file_range = |file: &str, side, start_line, end_line| FileRange {
            file: file.to_owned(),
            side,
            range: LineRange {
                start_line,
                end_line,
            },
        };
        setup
            .moves
            .moved
            .push(block(("src/old.rs", 1, 10), ("src/a.rs", 20), &[22, 23]));
        let mut output = output();
        let mut moved = step(
            "s4",
            "src/a.rs",
            LineSide::Head,
            (20, 29),
            FragmentKind::Moved,
        );
        moved.moved_from = Some(MovedFrom {
            file: "src/old.rs".to_owned(),
            base_start: 1,
            base_end: 10,
        });
        output.steps.push(moved);
        let verified = setup
            .run(&output)
            .expect("a claim matching the moved block");
        assert_eq!(
            verified.moves,
            [(
                StepId("f1.4".to_owned()),
                MoveFact {
                    from: file_range("src/old.rs", LineSide::Base, 1, 10),
                    badge: None,
                    differing_lines: 2,
                }
            )]
        );
        setup.moves.moved[0] = block(("src/old.rs", 1, 10), ("src/a.rs", 20), &[]);
        let verified = setup.run(&output).expect("identical move");
        assert_eq!(
            verified.moves[0].1.badge,
            Some(ProvenanceBadge::TextIdentical)
        );

        let mut wrong = output.clone();
        if let Some(from) = wrong.steps[3].moved_from.as_mut() {
            from.base_start = 20;
            from.base_end = 25;
        }
        wrong.steps[0].kind = FragmentKind::Moved;
        wrong.steps[1].moved_from = output.steps[3].moved_from.clone();
        let issues = setup.issues(&wrong);
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::MoveClaimMismatch; 3],
            "{issues:#?}"
        );
        assert!(
            issues[2]
                .message
                .contains("comes from src/old.rs base lines 1-10")
        );

        setup.moves.moved.clear();
        let unconfirmed = setup
            .run(&output)
            .expect("a claim without a moved block stays an LLM claim");
        assert!(unconfirmed.moves.is_empty());
    }

    #[test]
    fn thread_aliases_must_be_listed_and_answered_once() {
        let mut setup = Setup::new();
        setup.aliases = vec!["t1".to_owned(), "t2".to_owned()];
        let mut output = output();
        let status = output.thread_statuses[0].clone();
        output.thread_statuses.push(AgentThreadStatus {
            thread_alias: "t3".to_owned(),
            ..status.clone()
        });
        output.thread_statuses.push(status);
        let issues = setup.issues(&output);
        assert_eq!(
            kinds(&issues),
            [
                VerifyIssueKind::UnknownThread,
                VerifyIssueKind::DuplicateId,
                VerifyIssueKind::ThreadStatusMissing,
            ],
            "{issues:#?}"
        );
    }

    #[test]
    fn output_for_another_flow_is_rejected() {
        let mut output = output();
        output.flow_id = FlowId("f2".to_owned());
        let issues = Setup::new().issues(&output);
        assert_eq!(kinds(&issues), [VerifyIssueKind::UnknownReference]);
    }

    #[test]
    fn wording_hits_are_warnings_not_rejections() {
        let mut output = output();
        output.steps[1].why = "No risk: verified.".to_owned();
        let verified = Setup::new().run(&output).expect("accepted");
        let phrases: Vec<&str> = verified
            .warnings
            .iter()
            .map(|w| w.phrase.as_str())
            .collect();
        assert_eq!(phrases, ["No risk", "verified"]);
        assert_eq!(verified.warnings[0].location, "steps[1].why");
    }

    fn file_range(file: &str, side: LineSide, start_line: u32, end_line: u32) -> FileRange {
        FileRange {
            file: file.to_owned(),
            side,
            range: LineRange {
                start_line,
                end_line,
            },
        }
    }

    /// A deterministic block moved from base lines `from` (file, first, last) to head lines starting at `to` (file,
    /// first), line for line; the head lines in `differing` (and their base counterparts) differ, the rest align.
    /// Every base line of the origin was removed.
    fn block(from: (&str, u32, u32), to: (&str, u32), differing: &[u32]) -> MovedBlock {
        let (file, first, last) = from;
        let offset = |head: u32| head - to.1 + first;
        let head_last = to.1 + (last - first);
        let mut aligned: Vec<AlignedRun> = Vec::new();
        for head in (to.1..=head_last).filter(|line| !differing.contains(line)) {
            match aligned.last_mut() {
                Some(run) if run.head_start + run.len == head => run.len += 1,
                _ => aligned.push(AlignedRun {
                    base_start: offset(head),
                    head_start: head,
                    len: 1,
                }),
            }
        }
        MovedBlock {
            from: file_range(file, LineSide::Base, first, last),
            to: file_range(to.0, LineSide::Head, to.1, head_last),
            identical: differing.is_empty(),
            differing_head_lines: differing.to_vec(),
            differing_base_lines: differing.iter().map(|&head| offset(head)).collect(),
            removed_base_lines: (first..=last).collect(),
            aligned,
        }
    }

    /// The output plus one `moved` step at head lines `lines` of `src/a.rs` claiming `claim` (file, base lines).
    fn with_moved_step(lines: (u32, u32), claim: (&str, u32, u32)) -> FlowAnalysisOutput {
        let mut output = output();
        let mut moved = step("s4", "src/a.rs", LineSide::Head, lines, FragmentKind::Moved);
        moved.moved_from = Some(MovedFrom {
            file: claim.0.to_owned(),
            base_start: claim.1,
            base_end: claim.2,
        });
        output.steps.push(moved);
        output
    }

    #[test]
    fn confirmed_move_covers_the_removed_lines_of_its_claim() {
        let mut setup = Setup::new();
        setup
            .moves
            .moved
            .push(block(("src/gone.rs", 1, 5), ("src/a.rs", 20), &[]));
        let without_base_step = |claim| {
            let mut output = with_moved_step((20, 24), claim);
            output.steps.remove(2);
            output.edges.pop();
            output
        };
        let verified = setup
            .run(&without_base_step(("src/gone.rs", 1, 5)))
            .expect("the moved step accounts for the removed lines of its original");
        assert_eq!(verified.moves.len(), 1);

        let issues = setup.issues(&without_base_step(("src/gone.rs", 2, 5)));
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::ChangedLineUncovered],
            "an unconfirmed claim is no contradiction, but covers nothing: {issues:#?}"
        );
        assert!(issues[0].message.contains("base lines 1-4 of src/gone.rs"));
    }

    #[test]
    fn move_fact_only_covers_lines_inside_one_moved_block() {
        let mut setup = Setup::new();
        // Identical move old.rs 1-10 → a.rs 20-29; a second move old.rs 11-15 → a.rs 30-34 with line 31 changed.
        setup
            .moves
            .moved
            .push(block(("src/old.rs", 1, 10), ("src/a.rs", 20), &[]));
        setup
            .moves
            .moved
            .push(block(("src/old.rs", 11, 15), ("src/a.rs", 30), &[31, 34]));
        let fact = |lines, claim| {
            let verified = setup.run(&with_moved_step(lines, claim)).expect("accepted");
            verified.moves.into_iter().map(|(_, fact)| fact).next()
        };
        let identical = |first, last| MoveFact {
            from: file_range("src/old.rs", LineSide::Base, first, last),
            badge: Some(ProvenanceBadge::TextIdentical),
            differing_lines: 0,
        };
        assert_eq!(
            fact((20, 29), ("src/old.rs", 1, 10)),
            Some(identical(1, 10))
        );
        assert_eq!(
            fact((22, 27), ("src/old.rs", 3, 8)),
            Some(identical(3, 8)),
            "a part of the block: the fact names the claimed lines"
        );
        assert_eq!(
            fact((22, 27), ("src/old.rs", 2, 7)),
            None,
            "the claimed lines are not the step's counterpart"
        );
        assert_eq!(
            fact((18, 25), ("src/old.rs", 1, 10)),
            None,
            "starts before the block"
        );
        assert_eq!(
            fact((20, 30), ("src/old.rs", 1, 10)),
            None,
            "ends after the identical block: line 30 is not covered by the identical comparison"
        );
        assert_eq!(
            fact((25, 32), ("src/old.rs", 1, 15)),
            None,
            "across two blocks"
        );
        assert_eq!(
            fact((22, 27), ("src/old.rs", 1, 12)),
            None,
            "claim wider than the block's origin"
        );
        assert_eq!(
            fact((30, 33), ("src/old.rs", 11, 14)),
            Some(MoveFact {
                from: file_range("src/old.rs", LineSide::Base, 11, 14),
                badge: None,
                differing_lines: 1,
            }),
            "differing lines are counted inside the step"
        );
        assert_eq!(
            fact((31, 33), ("src/old.rs", 12, 14)),
            None,
            "a step starting at a differing line has no aligned counterpart"
        );

        let issues = setup.issues(&with_moved_step((22, 27), ("src/old.rs", 20, 25)));
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::MoveClaimMismatch],
            "{issues:#?}"
        );
        let issues = setup.issues(&with_moved_step((22, 27), ("src/a.rs", 1, 10)));
        assert_eq!(
            kinds(&issues),
            [VerifyIssueKind::MoveClaimMismatch],
            "other origin file"
        );
    }

    #[test]
    fn impact_refs_must_be_outside_the_diff() {
        let setup = Setup::new();
        let with_impact = |file: &str, lines: (u32, u32)| {
            let mut output = output();
            output.impact_refs[0].file = file.to_owned();
            (
                output.impact_refs[0].start_line,
                output.impact_refs[0].end_line,
            ) = lines;
            output
        };
        assert!(
            setup.run(&with_impact("src/a.rs", (1, 9))).is_ok(),
            "outside"
        );
        let inside = setup.issues(&with_impact("src/a.rs", (10, 12)));
        assert_eq!(kinds(&inside), [VerifyIssueKind::ImpactInsideDiff]);
        let partial = setup.issues(&with_impact("src/a.rs", (12, 15)));
        assert_eq!(kinds(&partial), [VerifyIssueKind::ImpactInsideDiff]);
        assert!(
            partial[0]
                .message
                .starts_with("impact_refs[0]: lines 12 of src/a.rs are changed lines")
        );
    }

    #[test]
    fn file_too_large_to_read_is_its_own_issue() {
        let mut setup = Setup::new();
        setup
            .facts
            .insert_unread(LineSide::Head, "src/big.rs", 9_000_000);
        let mut output = output();
        output.impact_refs[0].file = "src/big.rs".to_owned();
        let issues = setup.issues(&output);
        assert_eq!(kinds(&issues), [VerifyIssueKind::FileTooLarge]);
        assert!(
            issues[0].message.contains("has 9000000 bytes"),
            "{issues:#?}"
        );
    }

    #[test]
    fn large_deletion_coverage_is_not_quadratic() {
        // 200,000 removed lines at one marker, covered by one head step; a per-line marker search is ~2·10^10
        // comparisons, interval accounting is a handful.
        let removed = 200_000;
        let mut setup = Setup::new();
        setup.files = vec![FileDiff {
            path: "src/big.rs".to_owned(),
            old_path: None,
            status: FileStatus::Modified,
            binary: false,
            hunks: vec![hunk("h1", (1000, removed), (999, 0))],
        }];
        let lines = vec![ranges("src/big.rs", LineSide::Base, 1000, 999 + removed)];
        setup.plan.flow_lines = BTreeMap::from([(FlowId("f1".to_owned()), lines)]);
        let file = |line_count| FileFacts {
            line_count,
            blank_lines: Vec::new(),
        };
        setup.facts.insert(LineSide::Head, "src/big.rs", file(2000));
        setup
            .facts
            .insert(LineSide::Base, "src/big.rs", file(300_000));
        let mut output = output();
        output.steps.truncate(1);
        output.steps[0].annotations.clear();
        output.steps.push(step(
            "s2",
            "src/big.rs",
            LineSide::Head,
            (990, 1000),
            FragmentKind::DeletedSite,
        ));
        output.edges = vec![edge("s1", "s2")];
        output.impact_refs.clear();
        output.pattern_repetitions.clear();
        let started = std::time::Instant::now();
        let verified = setup
            .run(&output)
            .expect("the marker after line 999 is inside the step");
        assert_eq!(verified.covered[0].ranges.len(), 1);
        output.steps.pop();
        output.edges.clear();
        let issues = setup.issues(&output);
        assert_eq!(kinds(&issues), [VerifyIssueKind::ChangedLineUncovered]);
        assert!(
            issues[0]
                .message
                .starts_with("base lines 1000-200999 of src/big.rs")
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn many_wide_steps_and_impact_refs_over_many_changes_are_not_quadratic() {
        // 10,000 base steps and 10,000 impact refs, each over a whole file with 50,000 one-line changes: a scan
        // (or a message listing every span) per step or ref is 5·10^8 steps per kind, binary searches a few.
        const HUNKS: u32 = 50_000;
        const WIDE: usize = 10_000;
        let last = 2 * HUNKS + 1;
        let mut setup = Setup::new();
        setup.files = vec![FileDiff {
            path: "src/big.rs".to_owned(),
            old_path: None,
            status: FileStatus::Modified,
            binary: false,
            hunks: (1..=HUNKS)
                .map(|n| hunk(&format!("h{n}"), (2 * n, 1), (2 * n, 1)))
                .collect(),
        }];
        setup.plan.flow_lines = BTreeMap::from([(FlowId("f1".to_owned()), Vec::new())]);
        for side in [LineSide::Head, LineSide::Base] {
            let facts = FileFacts {
                line_count: last,
                blank_lines: Vec::new(),
            };
            setup.facts.insert(side, "src/big.rs", facts);
        }
        let mut output = output();
        output.steps.truncate(1);
        output.edges.clear();
        output.pattern_repetitions.clear();
        output.steps.extend((0..WIDE).map(|n| {
            let id = format!("b{n}");
            step(
                &id,
                "src/big.rs",
                LineSide::Base,
                (1, last),
                FragmentKind::DeletedSite,
            )
        }));
        let impact = AgentImpactRef {
            step_id: "s1".to_owned(),
            file: "src/big.rs".to_owned(),
            start_line: 1,
            end_line: last,
            ..output.impact_refs[0].clone()
        };
        output.impact_refs = vec![impact; WIDE];
        let started = std::time::Instant::now();
        let issues = setup.issues(&output);
        let elapsed = started.elapsed();
        let count = |kind| issues.iter().filter(|issue| issue.kind == kind).count();
        assert_eq!(count(VerifyIssueKind::BaseSideMisused), WIDE);
        assert_eq!(count(VerifyIssueKind::ImpactInsideDiff), WIDE);
        assert_eq!(issues.len(), 2 * WIDE, "{:#?}", &issues[..3]);
        assert!(
            issues[0].message.contains("base lines 1, 3, 5 and more"),
            "{}",
            issues[0].message
        );
        assert!(
            issues[WIDE]
                .message
                .contains("lines 2, 4, 6 and more of src/big.rs are changed lines"),
            "{}",
            issues[WIDE].message
        );
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    }
}
