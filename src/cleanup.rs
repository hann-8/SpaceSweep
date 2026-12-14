use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::checked_file::{self, CheckedFile, Identity, is_busy};
use crate::review::{Node, Review};
use crate::rules::{self, Action, RULES_TEXT, Rule};
use crate::scan::{Candidate, Report};
use crate::store::{Store, digest};
use crate::windows::{self, Folder, Location, Stamp, Volume};

#[derive(Deserialize, Serialize)]
struct Snapshot {
    rules: String,
    candidates: Vec<Candidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    review_groups: Vec<ScopedReview>,
}

#[derive(Deserialize, Serialize)]
struct ScopedReview {
    review: Review,
    target: Option<ReviewTarget>,
}

#[derive(Deserialize, Serialize)]
struct ReviewTarget {
    rule_id: String,
    root: Location,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    blocked_by: Option<String>,
}

fn same_location(a: &Location, b: &Location) -> bool {
    a.volume == b.volume
        && windows::relative_to(&a.relative, &b.relative)
            .is_some_and(|suffix| suffix.as_os_str().is_empty())
}

fn within_root(location: &Location, root: &Location, recursive: bool) -> bool {
    if location.volume != root.volume {
        return false;
    }
    let Some(relative) = windows::relative_to(&location.relative, &root.relative) else {
        return false;
    };
    let depth = relative.components().count();
    if recursive { depth >= 1 } else { depth == 1 }
}

impl ReviewTarget {
    fn contains(&self, candidate: &Candidate, recursive: bool) -> bool {
        self.rule_id == candidate.rule_id
            && same_location(&self.root, &candidate.root)
            && within_root(&candidate.location, &self.root, recursive)
    }
}

#[derive(Deserialize, Serialize)]
struct Plan {
    rules: String,
    items: Vec<PlanItem>,
}

#[derive(Debug, Deserialize, Serialize)]
struct PlanItem {
    candidate: Candidate,
    identity: Identity,
    path: PathBuf,
    allocated_bytes: u64,
}

struct ReadyRules {
    rules: HashMap<String, Rule>,
    fixed_roots: HashMap<String, Vec<Location>>,
    checked: HashMap<(String, Location), std::result::Result<(), String>>,
}

impl ReadyRules {
    fn new(volumes: &[Volume]) -> Result<Self> {
        let mut rules = HashMap::new();
        let mut fixed_roots = HashMap::new();
        for rule in rules::load()?.into_iter().filter(|r| r.action.can_delete()) {
            if !matches!(rule.anchor, Folder::Discovered) {
                let roots = rule.locations(volumes, &HashSet::new()).unwrap_or_default();
                fixed_roots.insert(rule.id.clone(), roots);
            }
            rules.insert(rule.id.clone(), rule);
        }
        Ok(Self {
            rules,
            fixed_roots,
            checked: HashMap::new(),
        })
    }

    fn rule(&self, rule_id: &str) -> Option<&Rule> {
        self.rules.get(rule_id)
    }

    fn blocked_reason(&self, rule_id: &str, root: &Location) -> Option<&str> {
        match self.checked.get(&(rule_id.to_owned(), root.clone()))? {
            Ok(()) => None,
            Err(reason) => Some(reason.as_str()),
        }
    }

    fn check_root(
        &mut self,
        rule_id: &str,
        root: &Location,
        volumes: &[Volume],
    ) -> std::result::Result<&Rule, String> {
        let Some(rule) = self.rules.get(rule_id) else {
            return Err("rule_not_ready".into());
        };
        let key = (rule_id.to_owned(), root.clone());
        if !self.checked.contains_key(&key) {
            let status = if let Err(error) = windows::check_directory(root) {
                Err(open_reason(&error).to_owned())
            } else if !matches!(rule.anchor, Folder::Discovered)
                && !self.fixed_roots.get(rule_id).is_some_and(|allowed| {
                    allowed.iter().any(|known| same_location(known, root))
                })
            {
                Err("rule_not_ready".into())
            } else if let Some(reason) = rule.block_reason(root, volumes) {
                Err(reason)
            } else {
                Ok(())
            };
            self.checked.insert(key.clone(), status);
        }
        match &self.checked[&key] {
            Ok(()) => Ok(&self.rules[rule_id]),
            Err(reason) => Err(reason.clone()),
        }
    }
}

fn eligible<'a>(
    candidate: &Candidate,
    ready: &'a mut ReadyRules,
    volumes: &[Volume],
    now: u64,
) -> std::result::Result<&'a Rule, String> {
    let rule = ready.check_root(&candidate.rule_id, &candidate.root, volumes)?;
    if !within_root(&candidate.location, &candidate.root, rule.recursive()) {
        return Err("rule_not_ready".into());
    }
    if !rule.matches(&candidate.location.relative, candidate.stamp, now) {
        return Err("rule_not_ready".into());
    }
    Ok(rule)
}

pub fn save_scan(store: &Store, report: &mut Report) -> Result<()> {
    let review_groups = report
        .discovery
        .iter()
        .flat_map(|discovery| &discovery.findings)
        .filter_map(|finding| {
            let review = finding.review.clone()?;
            let target = finding.preview.as_ref().and_then(|preview| {
                let root = windows::locate(&finding.path, &report.volumes)?;
                Some(ReviewTarget {
                    rule_id: preview.rule_id.clone(),
                    root,
                    blocked_by: preview.blocked_by.clone(),
                })
            });
            Some(ScopedReview { review, target })
        })
        .collect();
    let snapshot = Snapshot {
        rules: digest(RULES_TEXT.as_bytes()),
        candidates: std::mem::take(&mut report.candidates),
        review_groups,
    };
    let (id, path) = store.write("scan", &snapshot)?;
    report.scan_id = Some(id);
    report.scan_file = Some(path);
    Ok(())
}

#[derive(Debug, Default, Serialize)]
struct Group {
    rule_id: String,
    label: String,
    volume: PathBuf,
    files: u64,
    logical_bytes: u64,
    allocated_bytes: u64,
    note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<Review>,
}

#[derive(Debug, Serialize)]
pub struct Preview {
    plan_id: String,
    plan_file: PathBuf,
    action: &'static str,
    prune_empty_directories: bool,
    groups: Vec<Group>,
    blocked_roots: BTreeMap<String, u64>,
    not_included: BTreeMap<String, u64>,
    files: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include_groups: Vec<Node>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_groups: Vec<Node>,
}

fn root_key(rule_id: &str, root: &Location) -> (String, String, String) {
    (
        rule_id.to_owned(),
        root.volume.to_ascii_lowercase(),
        root.relative.to_string_lossy().to_lowercase(),
    )
}

pub struct Selections {
    pub scans: Vec<String>,
    pub include_group: Vec<String>,
    pub exclude_group: Vec<String>,
    pub exclude_rule: Vec<String>,
    pub exclude_volume: Vec<PathBuf>,
    pub exclude_file: Vec<PathBuf>,
}

fn resolve_groups(ids: &[String], groups: &[ScopedReview]) -> Result<Vec<Node>> {
    ids.iter()
        .map(|id| {
            groups
                .iter()
                .find_map(|group| group.review.selection(id))
                .with_context(|| format!("unknown review group {id} in the supplied scans"))
        })
        .collect()
}

fn review_exclusion(
    review: Option<&Review>,
    include: &[Node],
    exclude: &[Node],
) -> Option<&'static str> {
    let matches = |groups: &[Node]| {
        review.is_some_and(|review| groups.iter().any(|group| review.contains(&group.id)))
    };
    if !include.is_empty() && !matches(include) {
        Some("outside_review_selection")
    } else if matches(exclude) {
        Some("excluded")
    } else {
        None
    }
}

pub fn plan(store: &Store, selections: Selections, cancel: &AtomicBool) -> Result<Preview> {
    let volumes = windows::volumes()?;
    let mut ready = ReadyRules::new(&volumes)?;
    build_preview(store, selections, &volumes, &mut ready, cancel)
}

fn build_preview(
    store: &Store,
    selections: Selections,
    volumes: &[Volume],
    ready: &mut ReadyRules,
    cancel: &AtomicBool,
) -> Result<Preview> {
    let rule_digest = digest(RULES_TEXT.as_bytes());
    let mut candidates = Vec::new();
    let mut review_groups = Vec::new();
    for scan in selections.scans {
        let saved: Snapshot = store.read("scan", &scan)?;
        ensure!(saved.rules == rule_digest, "rules changed; run a new scan");
        candidates.extend(saved.candidates);
        review_groups.extend(saved.review_groups);
    }
    let include_groups = resolve_groups(&selections.include_group, &review_groups)?;
    let exclude_groups = resolve_groups(&selections.exclude_group, &review_groups)?;
    let targets: Vec<_> = review_groups
        .iter()
        .filter_map(|group| {
            let target = group.target.as_ref()?;
            let recursive = ready.rule(&target.rule_id).is_some_and(Rule::recursive);
            Some((target, recursive, &group.review))
        })
        .collect();
    let review_for = |candidate: &Candidate| {
        targets.iter().find_map(|(target, recursive, review)| {
            target.contains(candidate, *recursive).then_some(*review)
        })
    };
    let mut excluded_volumes = HashSet::new();
    for input in selections.exclude_volume {
        let input = windows::scope_path(&input)?;
        let location = windows::locate(&input, volumes).context("unknown excluded volume")?;
        ensure!(
            location.relative.as_os_str().is_empty(),
            "--exclude-volume requires a mount point"
        );
        excluded_volumes.insert(location.volume);
    }
    let excluded_files = selections
        .exclude_file
        .into_iter()
        .map(|p| {
            let input = windows::scope_path(&p)?;
            windows::locate(&input, volumes).context("excluded file is not on a local volume")
        })
        .collect::<Result<Vec<_>>>()?;
    let mut not_included = BTreeMap::new();
    let mut blocked_root_map = HashMap::new();
    for group in &review_groups {
        let Some(target) = &group.target else {
            continue;
        };
        let Some(reason) = &target.blocked_by else {
            continue;
        };
        if review_exclusion(Some(&group.review), &include_groups, &exclude_groups).is_some()
            || selections.exclude_rule.contains(&target.rule_id)
            || excluded_volumes.contains(&target.root.volume)
        {
            continue;
        }
        blocked_root_map.insert(root_key(&target.rule_id, &target.root), reason.clone());
    }
    let mut items = Vec::new();
    let mut identities = HashSet::new();
    let now = rules::windows_time_now();
    for candidate in candidates {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("plan cancelled");
        }
        let location = &candidate.location;
        if let Some(reason) =
            review_exclusion(review_for(&candidate), &include_groups, &exclude_groups)
        {
            count(&mut not_included, reason);
            continue;
        }
        if selections.exclude_rule.contains(&candidate.rule_id)
            || excluded_volumes.contains(&location.volume)
            || excluded_files.iter().any(|excluded| {
                excluded.volume == location.volume
                    && windows::relative_to(&location.relative, &excluded.relative)
                        .is_some_and(|suffix| suffix.as_os_str().is_empty())
            })
        {
            count(&mut not_included, "excluded");
            continue;
        }
        let rule_id = candidate.rule_id.clone();
        let root = candidate.root.clone();
        let item = match prepare_item(candidate, ready, volumes, now) {
            Ok(item) => item,
            Err(reason) => {
                if let Some(root_reason) = ready.blocked_reason(&rule_id, &root) {
                    blocked_root_map.insert(root_key(&rule_id, &root), root_reason.to_owned());
                }
                count(&mut not_included, &reason);
                continue;
            }
        };
        if !identities.insert((item.identity.serial, item.identity.file_id)) {
            count(&mut not_included, "duplicate");
            continue;
        }
        items.push(item);
    }
    let mut blocked_roots = BTreeMap::new();
    for reason in blocked_root_map.values() {
        count(&mut blocked_roots, reason);
    }
    items.sort_by(|a, b| {
        let sort_key = |item: &PlanItem| {
            item.candidate
                .location
                .relative
                .file_name()
                .is_some_and(|name| name == "index")
        };
        sort_key(a)
            .cmp(&sort_key(b))
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut groups = BTreeMap::new();
    for item in &items {
        let candidate = &item.candidate;
        let volume = volumes
            .iter()
            .find(|v| v.id == candidate.location.volume)
            .unwrap();
        let rule = ready.rule(&candidate.rule_id).unwrap();
        let review = review_for(candidate);
        let group = groups
            .entry((
                &candidate.rule_id,
                &candidate.location.volume,
                review.map(|review| &review.purpose.id),
            ))
            .or_insert_with(|| Group {
                rule_id: rule.id.clone(),
                label: rule.label.clone(),
                note: rule.note.clone(),
                volume: volume.mounts[0].clone(),
                review: review.cloned(),
                ..Default::default()
            });
        group.files += 1;
        group.logical_bytes = group.logical_bytes.saturating_add(candidate.stamp.size);
        group.allocated_bytes = group.allocated_bytes.saturating_add(item.allocated_bytes);
    }
    let files = items.len();
    let groups = groups.into_values().collect();
    let (plan_id, plan_file) = store.write(
        "plan",
        &Plan {
            rules: rule_digest,
            items,
        },
    )?;
    Ok(Preview {
        plan_id,
        plan_file,
        action: "permanent_delete",
        prune_empty_directories: true,
        groups,
        blocked_roots,
        not_included,
        files,
        include_groups,
        exclude_groups,
    })
}

fn count(totals: &mut BTreeMap<String, u64>, label: &str) {
    *totals.entry(label.to_owned()).or_default() += 1;
}

fn open_reason(error: &io::Error) -> &'static str {
    if is_busy(error) {
        return "in_use";
    }
    match error.kind() {
        io::ErrorKind::NotFound => "missing",
        io::ErrorKind::PermissionDenied => "access_denied",
        io::ErrorKind::Unsupported => "protected_path_or_file",
        _ => "verification_failed",
    }
}

fn prepare_item(
    candidate: Candidate,
    ready: &mut ReadyRules,
    volumes: &[Volume],
    now: u64,
) -> std::result::Result<PlanItem, String> {
    eligible(&candidate, ready, volumes, now)?;
    let handle =
        CheckedFile::open(&candidate.location, true).map_err(|e| open_reason(&e).to_owned())?;
    if handle.stamp != candidate.stamp {
        return Err("changed_since_scan".into());
    }
    Ok(PlanItem {
        path: windows::view(&candidate.location, volumes),
        candidate,
        identity: handle.identity.clone(),
        allocated_bytes: handle.allocated_bytes,
    })
}

#[derive(Debug, Serialize)]
struct Outcome {
    status: &'static str,
    reason: String,
    os_error: Option<String>,
}

impl Outcome {
    fn skip(reason: impl Into<String>) -> Self {
        Self {
            status: "skipped",
            reason: reason.into(),
            os_error: None,
        }
    }
}

fn perform(item: &PlanItem, rule: &Rule) -> Outcome {
    if let Some(reason) = rule.running_block_reason(&item.candidate.root) {
        return Outcome::skip(reason);
    }
    let location = &item.candidate.location;
    let handle = match CheckedFile::open(location, true) {
        Ok(handle) => handle,
        Err(error) => {
            return Outcome {
                os_error: Some(error.to_string()),
                ..Outcome::skip(open_reason(&error))
            };
        }
    };
    if handle.identity != item.identity || handle.stamp != item.candidate.stamp {
        return Outcome::skip("changed_since_preview");
    }
    match handle.request_deletion() {
        Ok(()) => {
            // A shared reader may keep a Win32 file pending deletion after our handle closes.
            let removed = matches!(fs::symlink_metadata(location.native()), Err(error) if error.kind() == io::ErrorKind::NotFound);
            if removed {
                Outcome {
                    status: "deleted",
                    reason: "deleted".into(),
                    os_error: None,
                }
            } else {
                Outcome {
                    status: "submitted",
                    reason: "deletion_pending_or_path_reused".into(),
                    os_error: None,
                }
            }
        }
        Err(error) => Outcome {
            status: "failed",
            reason: "delete_failed".into(),
            os_error: Some(error.to_string()),
        },
    }
}

#[derive(Debug, Serialize)]
struct VolumeChange {
    volume_id: String,
    mount: Option<PathBuf>,
    available_before: Option<u64>,
    available_after: Option<u64>,
    available_change_bytes: Option<i128>,
}

#[derive(Debug, Serialize)]
struct RootRemaining {
    rule_id: String,
    root: PathBuf,
    files: u64,
    logical_bytes: u64,
    reasons: BTreeMap<String, u64>,
}

#[derive(Debug, Serialize)]
pub struct ApplyReport {
    plan_id: String,
    elapsed_ms: u64,
    deleted_files: u64,
    deleted_logical_bytes: u64,
    submitted_files: u64,
    skipped_files: u64,
    failed_files: u64,
    unattempted_files: usize,
    removed_directories: u64,
    verified_absent_files: u64,
    remaining_in_roots: Vec<RootRemaining>,
    cancelled: bool,
    outcomes: BTreeMap<String, u64>,
    volumes: Vec<VolumeChange>,
    receipt_file: PathBuf,
    receipt_error: Option<String>,
}

pub fn apply(store: &Store, plan_id: String, cancel: &AtomicBool) -> Result<ApplyReport> {
    let started = Instant::now();
    ensure!(
        unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() } == 0,
        "apply requires a standard user session"
    );
    let _lock = store.acquire_apply_lock(&plan_id)?;
    let plan: Plan = store.read("plan", &plan_id)?;
    ensure!(
        plan.rules == digest(RULES_TEXT.as_bytes()),
        "rules changed; create a new preview"
    );
    let volumes = windows::volumes()?;
    let mut ready = ReadyRules::new(&volumes)?;
    let mut report = run_plan(store, plan_id, plan, &volumes, &mut ready, cancel)?;
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

fn available(volume: &str, volumes: &[Volume]) -> Option<u64> {
    let known = volumes.iter().find(|v| v.id == volume)?;
    windows::space(&known.id)
        .ok()
        .map(|space| space.available_bytes)
}

fn location_key(location: &Location) -> (String, String) {
    (
        location.volume.to_ascii_lowercase(),
        location.relative.to_string_lossy().to_lowercase(),
    )
}

fn collect_subdirectories(root: &Location) -> Vec<Location> {
    let mut result = Vec::new();
    let mut pending = vec![root.clone()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(directory.native()) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let stamp = Stamp::from(&meta);
            if !meta.is_dir() || stamp.attributes & windows::SKIP_ATTRIBUTES != 0 {
                continue;
            }
            let child = directory.child(entry.file_name());
            result.push(child.clone());
            pending.push(child);
        }
    }
    result.sort_by(|a, b| {
        Reverse(a.relative.components().count())
            .cmp(&Reverse(b.relative.components().count()))
            .then_with(|| a.relative.cmp(&b.relative))
    });
    result
}

fn inspect_remaining_root(
    rule_id: &str,
    root: &Location,
    rule: Option<&Rule>,
    volumes: &[Volume],
    planned: &HashMap<(String, String), (&'static str, String)>,
    now: u64,
) -> Option<RootRemaining> {
    let display = windows::view(root, volumes);
    if let Err(error) = windows::check_directory(root) {
        let mut reasons = BTreeMap::new();
        count(&mut reasons, open_reason(&error));
        return Some(RootRemaining {
            rule_id: rule_id.to_owned(),
            root: display,
            files: 0,
            logical_bytes: 0,
            reasons,
        });
    }
    let recursive = rule.is_some_and(Rule::recursive);
    let mut files = 0u64;
    let mut logical_bytes = 0u64;
    let mut reasons = BTreeMap::new();
    let mut pending = vec![root.clone()];
    while let Some(directory) = pending.pop() {
        let entries = match fs::read_dir(directory.native()) {
            Ok(entries) => entries,
            Err(error) => {
                count(&mut reasons, open_reason(&error));
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let stamp = Stamp::from(&meta);
            if stamp.attributes & windows::SKIP_ATTRIBUTES != 0 {
                continue;
            }
            let location = directory.child(entry.file_name());
            if meta.is_dir() {
                if recursive {
                    pending.push(location);
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            files += 1;
            logical_bytes = logical_bytes.saturating_add(stamp.size);
            let reason = match planned.get(&location_key(&location)) {
                Some(("deleted", _)) => "recreated",
                Some(("submitted", _)) => "deletion_pending_or_recreated",
                Some(("skipped" | "failed", reason)) => reason.as_str(),
                Some(("unattempted", _)) => "unattempted",
                _ => {
                    if rule.is_some_and(|rule| rule.matches(&location.relative, stamp, now)) {
                        "new_or_not_in_plan"
                    } else {
                        "outside_rule"
                    }
                }
            };
            count(&mut reasons, reason);
        }
    }
    (files > 0 || !reasons.is_empty()).then_some(RootRemaining {
        rule_id: rule_id.to_owned(),
        root: display,
        files,
        logical_bytes,
        reasons,
    })
}

fn run_plan(
    store: &Store,
    plan_id: String,
    plan: Plan,
    volumes: &[Volume],
    ready: &mut ReadyRules,
    cancel: &AtomicBool,
) -> Result<ApplyReport> {
    let (mut receipt, receipt_file) = store.receipt()?;
    let mut affected = BTreeMap::new();
    let mut involved_roots = BTreeMap::new();
    let mut planned = HashMap::new();
    for item in &plan.items {
        let id = &item.candidate.location.volume;
        affected.entry(id.clone()).or_insert_with(|| VolumeChange {
            mount: volumes
                .iter()
                .find(|volume| &volume.id == id)
                .map(|volume| volume.mounts[0].clone()),
            volume_id: id.clone(),
            available_before: available(id, volumes),
            available_after: None,
            available_change_bytes: None,
        });
        involved_roots
            .entry(root_key(&item.candidate.rule_id, &item.candidate.root))
            .or_insert_with(|| (item.candidate.rule_id.clone(), item.candidate.root.clone()));
        planned.insert(
            location_key(&item.candidate.location),
            ("unattempted", "unattempted".to_owned()),
        );
    }
    let mut report = ApplyReport {
        plan_id,
        elapsed_ms: 0,
        deleted_files: 0,
        deleted_logical_bytes: 0,
        submitted_files: 0,
        skipped_files: 0,
        failed_files: 0,
        unattempted_files: plan.items.len(),
        removed_directories: 0,
        verified_absent_files: 0,
        remaining_in_roots: Vec::new(),
        cancelled: false,
        outcomes: BTreeMap::new(),
        volumes: Vec::new(),
        receipt_file,
        receipt_error: None,
    };
    let now = rules::windows_time_now();
    let mut prunable_roots = BTreeMap::new();
    let mut attempted_removed = Vec::new();
    for item in &plan.items {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let outcome = match eligible(&item.candidate, ready, volumes, now) {
            Ok(rule) => {
                let can_prune = rule.recursive() && rule.action == Action::CacheFiles;
                let outcome = perform(item, rule);
                if can_prune && matches!(outcome.status, "deleted" | "submitted") {
                    prunable_roots
                        .entry(root_key(&item.candidate.rule_id, &item.candidate.root))
                        .or_insert_with(|| {
                            (item.candidate.rule_id.clone(), item.candidate.root.clone())
                        });
                }
                outcome
            }
            Err(reason) => Outcome::skip(reason),
        };
        match outcome.status {
            "deleted" => {
                report.deleted_files += 1;
                report.deleted_logical_bytes = report
                    .deleted_logical_bytes
                    .saturating_add(item.candidate.stamp.size);
                attempted_removed.push(&item.candidate.location);
            }
            "submitted" => {
                report.submitted_files += 1;
                attempted_removed.push(&item.candidate.location);
            }
            "skipped" => report.skipped_files += 1,
            _ => report.failed_files += 1,
        }
        planned.insert(
            location_key(&item.candidate.location),
            (outcome.status, outcome.reason.clone()),
        );
        report.unattempted_files -= 1;
        count(&mut report.outcomes, &outcome.reason);
        let entry = serde_json::json!({
            "path": item.path,
            "rule_id": item.candidate.rule_id,
            "outcome": outcome,
        });
        if let Err(error) = writeln!(receipt, "{entry}") {
            report.receipt_error = Some(error.to_string());
            break;
        }
    }
    if !report.cancelled && report.receipt_error.is_none() {
        'prune: for (rule_id, root) in prunable_roots.values() {
            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            if windows::check_directory(root).is_err() {
                continue;
            }
            if ready
                .rule(rule_id)
                .is_none_or(|rule| rule.running_block_reason(root).is_some())
            {
                continue;
            }
            for subdir in collect_subdirectories(root) {
                if cancel.load(Ordering::Relaxed) {
                    report.cancelled = true;
                    break 'prune;
                }
                let outcome = match checked_file::remove_empty_directory(&subdir) {
                    Ok(()) => {
                        report.removed_directories += 1;
                        Outcome {
                            status: "deleted",
                            reason: "deleted".into(),
                            os_error: None,
                        }
                    }
                    Err(error) if checked_file::is_not_empty(&error) => Outcome::skip("not_empty"),
                    Err(error) => Outcome {
                        os_error: Some(error.to_string()),
                        ..Outcome::skip(open_reason(&error))
                    },
                };
                let entry = serde_json::json!({
                    "kind": "directory",
                    "path": windows::view(&subdir, volumes),
                    "rule_id": rule_id,
                    "outcome": outcome,
                });
                if let Err(error) = writeln!(receipt, "{entry}") {
                    report.receipt_error = Some(error.to_string());
                    break 'prune;
                }
            }
        }
    }
    for location in attempted_removed {
        if matches!(fs::symlink_metadata(location.native()), Err(error) if error.kind() == io::ErrorKind::NotFound)
        {
            report.verified_absent_files += 1;
        }
    }
    for (rule_id, root) in involved_roots.values() {
        if let Some(remaining) =
            inspect_remaining_root(rule_id, root, ready.rule(rule_id), volumes, &planned, now)
        {
            report.remaining_in_roots.push(remaining);
        }
    }
    if let Err(error) = receipt.sync_data() {
        report.receipt_error = Some(error.to_string());
    }
    for mut change in affected.into_values() {
        change.available_after = available(&change.volume_id, volumes);
        change.available_change_bytes = change
            .available_after
            .zip(change.available_before)
            .map(|(after, before)| i128::from(after) - i128::from(before));
        report.volumes.push(change);
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{FileTimes, OpenOptions};
    use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    fn test_ready(rule: Rule, roots: Vec<Location>) -> ReadyRules {
        let id = rule.id.clone();
        ReadyRules {
            rules: HashMap::from([(id.clone(), rule)]),
            fixed_roots: HashMap::from([(id, roots)]),
            checked: HashMap::new(),
        }
    }

    fn write_old(path: &Path, value: &[u8], stamp: SystemTime) {
        let mut file = fs::File::create(path).unwrap();
        file.write_all(value).unwrap();
        file.set_times(FileTimes::new().set_created(stamp).set_modified(stamp))
            .unwrap();
    }

    fn from_fixture(rule: &Rule, root: &Location, name: &str) -> Candidate {
        let location = root.child(name);
        let stamp = windows::Stamp::from(&fs::symlink_metadata(location.native()).unwrap());
        Candidate {
            rule_id: rule.id.clone(),
            root: root.clone(),
            location,
            stamp,
        }
    }

    #[test]
    fn review_selection_keeps_other_scopes_and_excluded_children_out_of_the_plan() {
        let fixture = tempfile::tempdir().unwrap();
        let store = Store::open(Some(fixture.path())).unwrap();
        let volumes = windows::volumes().unwrap();
        let rule = rules::load()
            .unwrap()
            .into_iter()
            .find(|rule| rule.action == Action::OldTemp)
            .unwrap();
        let old = SystemTime::now() - Duration::from_secs(9 * 24 * 60 * 60);
        let roots: Vec<_> = ["resources", "scripts", "other"]
            .into_iter()
            .map(|name| {
                let directory = fixture.path().join(name);
                fs::create_dir(&directory).unwrap();
                write_old(&directory.join("sample.tmp"), &[0; 32], old);
                windows::locate(&directory, &volumes).unwrap()
            })
            .collect();
        let node = |id: &str| Node {
            id: id.into(),
            label: id.into(),
        };
        let review = |purpose: &str| Review {
            owner: node("example"),
            feature: node("example/web"),
            purpose: node(purpose),
            usage: String::new(),
            impact: String::new(),
        };
        let review_groups: Vec<_> = ["example/web/resources", "example/web/scripts"]
            .into_iter()
            .zip(&roots)
            .map(|(purpose, root)| ScopedReview {
                review: review(purpose),
                target: Some(ReviewTarget {
                    rule_id: rule.id.clone(),
                    root: root.clone(),
                    blocked_by: None,
                }),
            })
            .collect();
        assert!(resolve_groups(&["example/typo".into()], &review_groups).is_err());
        let snapshot = Snapshot {
            rules: digest(RULES_TEXT.as_bytes()),
            candidates: roots
                .iter()
                .map(|root| from_fixture(&rule, root, "sample.tmp"))
                .collect(),
            review_groups,
        };
        let (scan, _) = store.write("scan", &snapshot).unwrap();
        let mut ready = test_ready(rule, roots);
        let preview = build_preview(
            &store,
            Selections {
                scans: vec![scan],
                include_group: vec!["example/web".into()],
                exclude_group: vec!["example/web/scripts".into()],
                exclude_rule: Vec::new(),
                exclude_volume: Vec::new(),
                exclude_file: Vec::new(),
            },
            &volumes,
            &mut ready,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.files, 1);
        assert_eq!(preview.not_included["excluded"], 1);
        assert_eq!(preview.not_included["outside_review_selection"], 1);
        let saved: Plan = store.read("plan", &preview.plan_id).unwrap();
        assert_eq!(
            saved.items[0].path,
            fixture.path().join("resources/sample.tmp")
        );
        assert_eq!(
            preview.groups[0].review.as_ref().unwrap().purpose.id,
            "example/web/resources"
        );
    }

    #[test]
    fn previews_preserve_replacements_locked_files_and_hard_links() {
        let fixture = tempfile::tempdir().unwrap();
        let volumes = windows::volumes().unwrap();
        let root = windows::locate(fixture.path(), &volumes).unwrap();
        let rule = rules::load()
            .unwrap()
            .into_iter()
            .find(|r| r.action == Action::OldTemp)
            .unwrap();
        let mut ready = test_ready(rule.clone(), vec![root.clone()]);
        let old = SystemTime::now() - Duration::from_secs(9 * 24 * 60 * 60);
        for name in [
            "allowed.tmp",
            "replaced.tmp",
            "locked.tmp",
            "busy-at-preview.tmp",
            "hardlink.tmp",
        ] {
            write_old(&fixture.path().join(name), &[1, 2, 3, 4], old);
        }
        let hardlink = fixture.path().join("has-link.bin");
        fs::hard_link(fixture.path().join("hardlink.tmp"), &hardlink).unwrap();
        let _preview_lock = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(fixture.path().join("busy-at-preview.tmp"))
            .unwrap();
        let now = rules::windows_time_now();
        assert_eq!(
            prepare_item(
                from_fixture(&rule, &root, "busy-at-preview.tmp"),
                &mut ready,
                &volumes,
                now
            )
            .unwrap_err(),
            "in_use"
        );
        assert_eq!(
            prepare_item(
                from_fixture(&rule, &root, "hardlink.tmp"),
                &mut ready,
                &volumes,
                now
            )
            .unwrap_err(),
            "protected_path_or_file"
        );
        let items: Vec<_> = ["allowed.tmp", "replaced.tmp", "locked.tmp"]
            .into_iter()
            .map(|name| {
                prepare_item(from_fixture(&rule, &root, name), &mut ready, &volumes, now).unwrap()
            })
            .collect();
        let plan = Plan {
            rules: digest(RULES_TEXT.as_bytes()),
            items,
        };
        let store = Store::open(Some(fixture.path())).unwrap();
        let (id, _) = store.write("plan", &plan).unwrap();
        let replaced = fixture.path().join("replaced.tmp");
        fs::rename(&replaced, fixture.path().join("replaced-before.bin")).unwrap();
        write_old(&replaced, &[5, 6, 7, 8], old);
        let locked = fixture.path().join("locked.tmp");
        let _lock = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();

        let result = run_plan(
            &store,
            id.clone(),
            store.read("plan", &id).unwrap(),
            &volumes,
            &mut ready,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(result.deleted_files, 1);
        assert_eq!(result.deleted_logical_bytes, 4);
        assert_eq!(result.outcomes["changed_since_preview"], 1);
        assert_eq!(result.outcomes["in_use"], 1);
        assert!(result.volumes[0].available_before.is_some());
        assert!(result.volumes[0].available_after.is_some());
        assert!(!fixture.path().join("allowed.tmp").exists());
        assert_eq!(fs::read(&replaced).unwrap(), [5, 6, 7, 8]);
        assert_eq!(fs::read(hardlink).unwrap(), [1, 2, 3, 4]);

        let cancelled = run_plan(
            &store,
            id.clone(),
            store.read("plan", &id).unwrap(),
            &volumes,
            &mut ready,
            &AtomicBool::new(true),
        )
        .unwrap();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.unattempted_files, 3);
        let repeated = run_plan(
            &store,
            id.clone(),
            store.read("plan", &id).unwrap(),
            &volumes,
            &mut ready,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(repeated.deleted_files, 0);
        assert_eq!(repeated.outcomes["missing"], 1);
    }

    #[test]
    fn edited_preview_and_malformed_id_are_rejected() {
        let fixture = tempfile::tempdir().unwrap();
        let store = Store::open(Some(fixture.path())).unwrap();
        let (id, path) = store
            .write("plan", &serde_json::json!({"items": []}))
            .unwrap();
        fs::write(path, "{}").unwrap();
        assert!(store.read::<Plan>("plan", &id).is_err());
        assert!(store.read::<Plan>("plan", "..\\plan").is_err());
    }

    #[test]
    fn directory_replaced_by_a_junction_is_skipped() {
        let fixture = tempfile::tempdir().unwrap();
        let old_dir = fixture.path().join("planned");
        let other = fixture.path().join("outside-plan");
        fs::create_dir(&old_dir).unwrap();
        fs::create_dir(&other).unwrap();
        let age = SystemTime::now() - Duration::from_secs(9 * 24 * 60 * 60);
        write_old(&old_dir.join("sample.tmp"), &[1, 2], age);
        write_old(&other.join("sample.tmp"), &[3, 4], age);
        let volumes = windows::volumes().unwrap();
        let root = windows::locate(&old_dir, &volumes).unwrap();
        let rule = rules::load()
            .unwrap()
            .into_iter()
            .find(|r| r.action == Action::OldTemp)
            .unwrap();
        let mut ready = test_ready(rule.clone(), vec![root.clone()]);
        let item = prepare_item(
            from_fixture(&rule, &root, "sample.tmp"),
            &mut ready,
            &volumes,
            rules::windows_time_now(),
        )
        .unwrap();
        fs::rename(&old_dir, fixture.path().join("prior-directory")).unwrap();
        let junction = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "New-Item -ItemType Junction -Path $env:SPACESWEEP_TEST_LINK -Target $env:SPACESWEEP_TEST_TARGET -ErrorAction Stop | Out-Null"])
            .env("SPACESWEEP_TEST_LINK", &old_dir)
            .env("SPACESWEEP_TEST_TARGET", &other)
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(
            junction.status.success(),
            "{}",
            String::from_utf8_lossy(&junction.stderr)
        );
        let result = perform(&item, &rule);
        assert_eq!(result.reason, "protected_path_or_file");
        assert_eq!(fs::read(other.join("sample.tmp")).unwrap(), [3, 4]);
        fs::remove_dir(old_dir).unwrap();
    }

    fn scan_directory(path: &Path) -> Report {
        crate::scan::run(
            crate::scan::Options {
                volumes: Vec::new(),
                path: Some(path.to_owned()),
                deep: false,
                discover: true,
                top: 0,
                max_seconds: None,
                progress: false,
            },
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    #[test]
    fn discovered_chromium_cache_cleans_only_cache_files_and_keeps_root_and_profile_data() {
        let fixture = tempfile::tempdir().unwrap();
        let state_dir = fixture.path().join("state");
        let app_root = fixture.path().join("app");
        let profile = app_root.join("Default");
        let cache_data = profile.join("Cache/Cache_Data");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_data).unwrap();
        for name in ["index", "data_0", "data_1", "data_2", "data_3", "f_000001"] {
            fs::write(cache_data.join(name), b"cache-bytes").unwrap();
        }
        fs::write(profile.join("Cookies"), b"keep-cookies").unwrap();
        fs::write(profile.join("Preferences"), b"keep-prefs").unwrap();

        let mut report = scan_directory(&app_root);
        let findings = &report.discovery.as_ref().unwrap().findings;
        assert_eq!(findings.len(), 1);
        let preview_source = findings[0].preview.as_ref().unwrap();
        assert_eq!(preview_source.rule_id, "cache.chromium_disk");
        assert_eq!(preview_source.files, 6);
        assert!(preview_source.blocked_by.is_none());

        let store = Store::open(Some(&state_dir)).unwrap();
        save_scan(&store, &mut report).unwrap();
        let scan_id = report.scan_id.unwrap();
        let preview = plan(
            &store,
            Selections {
                scans: vec![scan_id],
                include_group: Vec::new(),
                exclude_group: Vec::new(),
                exclude_rule: Vec::new(),
                exclude_volume: Vec::new(),
                exclude_file: Vec::new(),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.files, 6);
        assert!(preview.prune_empty_directories);
        assert!(preview.blocked_roots.is_empty());

        let volumes = windows::volumes().unwrap();
        let mut ready = ReadyRules::new(&volumes).unwrap();
        let saved_plan: Plan = store.read("plan", &preview.plan_id).unwrap();
        let applied = run_plan(
            &store,
            preview.plan_id,
            saved_plan,
            &volumes,
            &mut ready,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(applied.deleted_files, 6);
        assert_eq!(applied.verified_absent_files, 6);
        assert_eq!(applied.removed_directories, 0);
        assert!(applied.remaining_in_roots.is_empty());
        assert!(cache_data.is_dir());
        assert!(fs::read_dir(&cache_data).unwrap().next().is_none());
        assert_eq!(fs::read(profile.join("Cookies")).unwrap(), b"keep-cookies");
        assert_eq!(
            fs::read(profile.join("Preferences")).unwrap(),
            b"keep-prefs"
        );
    }

    #[test]
    fn ancestor_lockfile_blocks_chromium_cache_with_app_running() {
        let fixture = tempfile::tempdir().unwrap();
        let state_dir = fixture.path().join("state");
        let app_root = fixture.path().join("app");
        let cache_data = app_root.join("Default/Cache/Cache_Data");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_data).unwrap();
        for name in ["index", "data_0", "f_000001"] {
            fs::write(cache_data.join(name), b"cache").unwrap();
        }
        fs::write(app_root.join("lockfile"), b"").unwrap();

        let mut report = scan_directory(&app_root);
        let findings = &report.discovery.as_ref().unwrap().findings;
        assert_eq!(findings.len(), 1);
        let preview_source = findings[0].preview.as_ref().unwrap();
        assert_eq!(preview_source.files, 0);
        assert_eq!(preview_source.blocked_by.as_deref(), Some("app_running"));
        assert!(report.candidates.is_empty());

        let store = Store::open(Some(&state_dir)).unwrap();
        save_scan(&store, &mut report).unwrap();
        let preview = plan(
            &store,
            Selections {
                scans: vec![report.scan_id.unwrap()],
                include_group: Vec::new(),
                exclude_group: Vec::new(),
                exclude_rule: Vec::new(),
                exclude_volume: Vec::new(),
                exclude_file: Vec::new(),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.files, 0);
        assert_eq!(preview.blocked_roots["app_running"], 1);
    }

    #[test]
    fn code_cache_apply_prunes_empty_subdirectories_and_keeps_root() {
        let fixture = tempfile::tempdir().unwrap();
        let state_dir = fixture.path().join("state");
        let app_root = fixture.path().join("app");
        let code_cache = app_root.join("Default/Code Cache");
        let index_dir = code_cache.join("js/index-dir");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&index_dir).unwrap();
        fs::write(code_cache.join("js/index"), b"idx").unwrap();
        fs::write(index_dir.join("the-real-index"), b"real").unwrap();

        let mut report = scan_directory(&app_root);
        let store = Store::open(Some(&state_dir)).unwrap();
        save_scan(&store, &mut report).unwrap();
        let preview = plan(
            &store,
            Selections {
                scans: vec![report.scan_id.unwrap()],
                include_group: Vec::new(),
                exclude_group: Vec::new(),
                exclude_rule: Vec::new(),
                exclude_volume: Vec::new(),
                exclude_file: Vec::new(),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.files, 2);

        let volumes = windows::volumes().unwrap();
        let mut ready = ReadyRules::new(&volumes).unwrap();
        let saved_plan: Plan = store.read("plan", &preview.plan_id).unwrap();
        let applied = run_plan(
            &store,
            preview.plan_id,
            saved_plan,
            &volumes,
            &mut ready,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(applied.deleted_files, 2);
        assert_eq!(applied.verified_absent_files, 2);
        assert_eq!(applied.removed_directories, 2);
        assert!(applied.remaining_in_roots.is_empty());
        assert!(code_cache.is_dir());
        assert!(!code_cache.join("js").exists());
        assert!(!index_dir.exists());
        let receipt_text = fs::read_to_string(&applied.receipt_file).unwrap();
        assert!(receipt_text.contains("\"kind\":\"directory\""));
    }

    #[test]
    fn new_file_written_after_plan_preserves_file_and_its_subdirectory() {
        let fixture = tempfile::tempdir().unwrap();
        let state_dir = fixture.path().join("state");
        let app_root = fixture.path().join("app");
        let code_cache = app_root.join("Default/Code Cache");
        let index_dir = code_cache.join("js/index-dir");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&index_dir).unwrap();
        fs::write(code_cache.join("js/index"), b"idx").unwrap();
        fs::write(index_dir.join("the-real-index"), b"real").unwrap();

        let mut report = scan_directory(&app_root);
        let store = Store::open(Some(&state_dir)).unwrap();
        save_scan(&store, &mut report).unwrap();
        let preview = plan(
            &store,
            Selections {
                scans: vec![report.scan_id.unwrap()],
                include_group: Vec::new(),
                exclude_group: Vec::new(),
                exclude_rule: Vec::new(),
                exclude_volume: Vec::new(),
                exclude_file: Vec::new(),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.files, 2);

        let new_file = index_dir.join("written-after-plan");
        fs::write(&new_file, b"fresh").unwrap();

        let volumes = windows::volumes().unwrap();
        let mut ready = ReadyRules::new(&volumes).unwrap();
        let saved_plan: Plan = store.read("plan", &preview.plan_id).unwrap();
        let applied = run_plan(
            &store,
            preview.plan_id,
            saved_plan,
            &volumes,
            &mut ready,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(applied.deleted_files, 2);
        assert_eq!(applied.verified_absent_files, 2);
        assert_eq!(applied.removed_directories, 0);
        assert_eq!(fs::read(&new_file).unwrap(), b"fresh");
        assert!(index_dir.is_dir());
        assert_eq!(applied.remaining_in_roots.len(), 1);
        assert_eq!(applied.remaining_in_roots[0].files, 1);
        assert_eq!(
            applied.remaining_in_roots[0].reasons["new_or_not_in_plan"],
            1
        );
    }

    #[test]
    fn cache_root_replaced_by_junction_after_plan_skips_everything() {
        let fixture = tempfile::tempdir().unwrap();
        let state_dir = fixture.path().join("state");
        let app_root = fixture.path().join("app");
        let cache_data = app_root.join("Default/Cache/Cache_Data");
        let outside = fixture.path().join("outside-target");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_data).unwrap();
        fs::create_dir_all(&outside).unwrap();
        for name in ["index", "data_0", "f_000001"] {
            fs::write(cache_data.join(name), b"planned").unwrap();
            fs::write(outside.join(name), b"keep-outside").unwrap();
        }

        let mut report = scan_directory(&app_root);
        let store = Store::open(Some(&state_dir)).unwrap();
        save_scan(&store, &mut report).unwrap();
        let preview = plan(
            &store,
            Selections {
                scans: vec![report.scan_id.unwrap()],
                include_group: Vec::new(),
                exclude_group: Vec::new(),
                exclude_rule: Vec::new(),
                exclude_volume: Vec::new(),
                exclude_file: Vec::new(),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.files, 3);

        fs::rename(&cache_data, fixture.path().join("moved-cache")).unwrap();
        let junction = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "New-Item -ItemType Junction -Path $env:SPACESWEEP_TEST_LINK -Target $env:SPACESWEEP_TEST_TARGET -ErrorAction Stop | Out-Null"])
            .env("SPACESWEEP_TEST_LINK", &cache_data)
            .env("SPACESWEEP_TEST_TARGET", &outside)
            .creation_flags(0x0800_0000)
            .output()
            .unwrap();
        assert!(
            junction.status.success(),
            "{}",
            String::from_utf8_lossy(&junction.stderr)
        );

        let volumes = windows::volumes().unwrap();
        let mut ready = ReadyRules::new(&volumes).unwrap();
        let saved_plan: Plan = store.read("plan", &preview.plan_id).unwrap();
        let applied = run_plan(
            &store,
            preview.plan_id,
            saved_plan,
            &volumes,
            &mut ready,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(applied.deleted_files, 0);
        assert_eq!(applied.skipped_files, 3);
        assert_eq!(applied.removed_directories, 0);
        for name in ["index", "data_0", "f_000001"] {
            assert_eq!(fs::read(outside.join(name)).unwrap(), b"keep-outside");
        }
        fs::remove_dir(&cache_data).unwrap();
    }

    #[test]
    fn preview_excludes_busy_files_as_in_use_and_hardlinks_as_protected() {
        let fixture = tempfile::tempdir().unwrap();
        let state_dir = fixture.path().join("state");
        let app_root = fixture.path().join("app");
        let cache_data = app_root.join("Default/Cache/Cache_Data");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&cache_data).unwrap();
        for name in ["index", "data_0", "f_000001", "f_000002"] {
            fs::write(cache_data.join(name), b"cache").unwrap();
        }
        let hardlink_alias = fixture.path().join("linked-outside.bin");
        fs::hard_link(cache_data.join("f_000002"), &hardlink_alias).unwrap();

        let mut report = scan_directory(&app_root);
        let store = Store::open(Some(&state_dir)).unwrap();
        save_scan(&store, &mut report).unwrap();

        let _lock = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(cache_data.join("f_000001"))
            .unwrap();
        let preview = plan(
            &store,
            Selections {
                scans: vec![report.scan_id.unwrap()],
                include_group: Vec::new(),
                exclude_group: Vec::new(),
                exclude_rule: Vec::new(),
                exclude_volume: Vec::new(),
                exclude_file: Vec::new(),
            },
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(preview.files, 2);
        assert_eq!(preview.not_included["in_use"], 1);
        assert_eq!(preview.not_included["protected_path_or_file"], 1);
        assert!(preview.blocked_roots.is_empty());
    }
}
