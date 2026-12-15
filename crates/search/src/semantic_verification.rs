use std::collections::BTreeMap;
use std::time::Duration;

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tracing::{debug, info, instrument};

use lean_dup_diagnostics::progress::Reporter;
use lean_dup_index::ComparisonEvidencePolicy;
use lean_dup_index::{HydratedDeclaration, ModuleClosureResolver, OpenedIndex, ProbeCacheEntry, ProbeStore};
use lean_dup_project::ResolvedWorkspace;
use lean_dup_worker::{ModuleDescriptor, ProbeBatch, ProbePair, ProbeResult, WorkerClient, WorkerError};

use crate::ranking::{ConfidenceTier, RankedReview, ReviewAction, ReviewPriority, ReviewRelation};
use crate::retrieval::{CandidateSet, CandidateSourceFamily, RetrievedCandidate};
use crate::semantic_reranking::{
    SearchSemanticObligationFact, SearchSemanticObligationKind, SearchSemanticObligationStatus,
    SearchSemanticObligationYield, SearchSemanticUnavailableReason,
};
use crate::{ProbePolicy, ProbeStatusBreakdown, Result};

const PROBE_CACHE_VERSION: &str = "semantic-probe-cache.v4";
const PROBE_POLICY_VERSION: &str = "semantic-probe-policy.v2";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const REDUCIBLE_DEFINITION_BUDGET_PERCENT: usize = 30;
const LOCAL_DUPLICATE_BUDGET_PERCENT: usize = 10;
const HIGH_RISK_BUDGET_PERCENT: usize = 10;

/// User-independent settings for bounded semantic verification.
///
/// The settings describe review-budget policy, not worker transport, Lean
/// reduction strategy, SQLite layout, or cache-key construction.
#[derive(Debug, Clone, Copy)]
pub struct ProbeSettings {
    pub policy: ProbePolicy,
    pub budget: usize,
    pub per_declaration_cap: usize,
    pub chunk_size: usize,
    /// Per-declaration elaboration heartbeat budget for probe pairs. `None` leaves
    /// the worker default; `Some(0)` disables the limit.
    pub max_heartbeats: Option<u64>,
}

/// Input for turning a cheap review queue into recoverable Lean probes.
///
/// Callers supply candidate and workspace facts; pair selection, cache
/// identity, worker chunking, heartbeat recovery, and diagnostics stay inside
/// this module.
pub struct SemanticVerificationInput<'a> {
    pub candidate_sets: &'a [CandidateSet],
    pub cheap_review: &'a RankedReview,
    pub local_index: VerificationIndex<'a>,
    pub workspace: &'a ResolvedWorkspace,
    pub comparison_policy: &'a ComparisonEvidencePolicy,
    pub enabled: bool,
    pub include_private: bool,
    pub include_generated: bool,
    pub settings: ProbeSettings,
    /// Audit-level worker client whose warm session (and imported environment)
    /// is reused for probe chunks. When absent, verification creates its own
    /// client — the standalone behavior non-audit callers rely on.
    pub worker: Option<&'a WorkerClient>,
}

/// The slice of an opened index that semantic verification needs.
///
/// Exposes an opaque probe cache; hides SQLite paths, table names,
/// declaration handles, and index construction. When a shared [`ProbeStore`]
/// is attached, probe verdicts are scoped by content + import-closure digests
/// and survive index rebuilds (see `docs/architecture/probe-cache-scoping.md`);
/// otherwise verdicts fall back to the per-index table.
#[derive(Debug, Clone, Copy)]
pub struct VerificationIndex<'a> {
    index: &'a OpenedIndex,
    probe_store: Option<&'a ProbeStore>,
}

impl<'a> VerificationIndex<'a> {
    #[cfg(test)]
    pub fn new(index: &'a OpenedIndex) -> Self {
        Self {
            index,
            probe_store: None,
        }
    }

    pub fn with_probe_store(index: &'a OpenedIndex, probe_store: &'a ProbeStore) -> Self {
        Self {
            index,
            probe_store: Some(probe_store),
        }
    }

    fn cached_probe(&self, cache_key: &str) -> Result<Option<lean_dup_worker::ProbeResult>> {
        match self.probe_store {
            Some(store) => Ok(store.cached_result(cache_key)?),
            None => Ok(self.index.cached_probe_result(cache_key)?),
        }
    }

    fn store_probes(&self, entries: &[ProbeCacheEntry]) -> Result<()> {
        match self.probe_store {
            Some(store) => {
                let rows = entries
                    .iter()
                    .map(|entry| (entry.cache_key.clone(), entry.result.clone()))
                    .collect::<Vec<_>>();
                Ok(store.store_results(&rows)?)
            }
            None => Ok(self.index.cache_probe_results(entries)?),
        }
    }
}

/// Semantic verification output for ranking and diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ProbeVerification {
    pub evidence: BTreeMap<String, SemanticEvidence>,
    pub diagnostics: ProbeDiagnostics,
}

/// Verified or intentionally unavailable semantic evidence for one review pair.
///
/// Ranking consumes this type instead of worker probe rows. That keeps worker
/// status strings, JSONL fields, cache keys, and Lean recovery policy inside
/// semantic verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SemanticEvidence {
    pub pair_id: String,
    pub kind: EvidenceKind,
    pub status: EvidenceStatus,
    pub obligation: SearchSemanticObligationKind,
    pub unavailable_reason: Option<SearchSemanticUnavailableReason>,
    pub summary: Option<String>,
}

impl SemanticEvidence {
    pub fn proof_grade(&self) -> bool {
        self.status == EvidenceStatus::Verified
    }

    fn rejected(pair_id: String, kind: EvidenceKind, summary: impl Into<String>) -> Self {
        Self {
            pair_id,
            kind,
            status: EvidenceStatus::Rejected,
            obligation: evidence_kind_obligation(kind),
            unavailable_reason: None,
            summary: Some(summary.into()),
        }
    }

    pub(crate) fn semantic_obligation_fact(&self) -> SearchSemanticObligationFact {
        SearchSemanticObligationFact {
            kind: self.obligation,
            status: match self.status {
                EvidenceStatus::Verified => SearchSemanticObligationStatus::Verified,
                EvidenceStatus::Rejected => SearchSemanticObligationStatus::Rejected,
                EvidenceStatus::Unavailable => SearchSemanticObligationStatus::Unavailable,
            },
            unavailable_reason: self.unavailable_reason,
        }
    }
}

/// User-meaningful semantic finding kinds. These are not worker protocol fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceKind {
    ExactTheorem,
    PermutedTheorem,
    Replacement,
    ReducibleDefinition,
    Specialization,
    LocalDuplicate,
    Unavailable,
}

/// Whether a planned proof obligation produced usable evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceStatus {
    Verified,
    Unavailable,
    Rejected,
}

/// Counters that explain semantic-probe cost and pruning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeDiagnostics {
    pub enabled: bool,
    pub policy: String,
    pub budget: usize,
    pub per_declaration_cap: usize,
    pub chunk_size: usize,
    pub candidates_considered: usize,
    pub planned_pairs: usize,
    pub skipped_by_policy: usize,
    pub skipped_by_budget: usize,
    pub cheap_summary_rejects: usize,
    pub planned_exact_theorem: usize,
    pub planned_permuted_theorem: usize,
    pub planned_replacement: usize,
    pub planned_reducible_definition: usize,
    pub planned_specialization: usize,
    pub planned_local_duplicate: usize,
    pub cached_hits: usize,
    pub worker_pairs: usize,
    pub worker_batches: usize,
    pub recovered_failures: usize,
    pub unavailable_results: usize,
    pub unavailable_unsupported: usize,
    pub unavailable_missing: usize,
    pub unavailable_timeout: usize,
    pub unavailable_internal: usize,
    pub unavailable_by_reason: BTreeMap<String, usize>,
    pub unavailable_by_obligation: BTreeMap<String, usize>,
    pub unavailable_by_module: BTreeMap<String, usize>,
    pub unavailable_by_origin: BTreeMap<String, usize>,
    pub status_by_source: BTreeMap<String, ProbeStatusBreakdown>,
    pub status_by_match_class: BTreeMap<String, ProbeStatusBreakdown>,
    pub verified_results: usize,
    pub rejected_results: usize,
    pub obligation_yield: Vec<SearchSemanticObligationYield>,
}

impl Default for ProbeDiagnostics {
    fn default() -> Self {
        Self {
            enabled: false,
            policy: "actionable".to_owned(),
            budget: 0,
            per_declaration_cap: 0,
            chunk_size: 0,
            candidates_considered: 0,
            planned_pairs: 0,
            skipped_by_policy: 0,
            skipped_by_budget: 0,
            cheap_summary_rejects: 0,
            planned_exact_theorem: 0,
            planned_permuted_theorem: 0,
            planned_replacement: 0,
            planned_reducible_definition: 0,
            planned_specialization: 0,
            planned_local_duplicate: 0,
            cached_hits: 0,
            worker_pairs: 0,
            worker_batches: 0,
            recovered_failures: 0,
            unavailable_results: 0,
            unavailable_unsupported: 0,
            unavailable_missing: 0,
            unavailable_timeout: 0,
            unavailable_internal: 0,
            unavailable_by_reason: BTreeMap::new(),
            unavailable_by_obligation: BTreeMap::new(),
            unavailable_by_module: BTreeMap::new(),
            unavailable_by_origin: BTreeMap::new(),
            status_by_source: BTreeMap::new(),
            status_by_match_class: BTreeMap::new(),
            verified_results: 0,
            rejected_results: 0,
            obligation_yield: Vec::new(),
        }
    }
}

/// Return the candidate sets worth ranking for the requested review queue.
///
/// Default review keeps only strong static candidates before semantic probing
/// and ranking. Diagnostics keep the full retrieval output.
/// This keeps reports actionable without changing retrieval diagnostics,
/// candidate-generation behavior, or index contents.
pub fn candidate_sets_for_review(
    candidate_sets: &[CandidateSet],
    compare_mathlib: bool,
    diagnostics: bool,
) -> Vec<CandidateSet> {
    if diagnostics {
        return candidate_sets.to_vec();
    }

    candidate_sets
        .iter()
        .filter_map(|set| {
            let candidates = set
                .candidates
                .iter()
                .filter(|candidate| !compare_mathlib || candidate.declaration.origin == "mathlib")
                .filter(|candidate| strong_static_evidence(candidate))
                .cloned()
                .collect::<Vec<_>>();
            (!candidates.is_empty()).then(|| CandidateSet {
                anchor: set.anchor.clone(),
                candidates,
            })
        })
        .collect()
}

#[instrument(skip_all, fields(budget = input.settings.budget, chunk_size = input.settings.chunk_size))]
pub fn verify_candidate_probes(
    input: SemanticVerificationInput<'_>,
    reporter: &mut Reporter,
) -> Result<ProbeVerification> {
    let mut diagnostics = ProbeDiagnostics {
        enabled: input.enabled,
        policy: probe_policy_label(input.settings.policy).to_owned(),
        budget: input.settings.budget,
        per_declaration_cap: input.settings.per_declaration_cap,
        chunk_size: input.settings.chunk_size,
        ..ProbeDiagnostics::default()
    };
    if !input.enabled || input.settings.budget == 0 || input.settings.chunk_size == 0 {
        return Ok(ProbeVerification {
            evidence: BTreeMap::new(),
            diagnostics,
        });
    }

    // Reuse the audit's warm worker session when one was threaded through:
    // a fresh client would spawn a fresh child and re-import the environment.
    let worker = input.worker.map_or_else(
        || WorkerClient::with_timeout(PROBE_TIMEOUT),
        |shared| shared.reconfigured(PROBE_TIMEOUT),
    );
    // Verdicts outlive their index. Read the actual prover identity before
    // looking up a pair, even on a warm audit with no new probes to run.
    let call = worker.version(input.workspace.root.clone())?;
    let version = call.rows.first().ok_or_else(|| WorkerError::Protocol {
        message: "worker returned no version for semantic probes".to_owned(),
    })?;
    let lean_version = version
        .lean_version
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| WorkerError::Protocol {
            message: "semantic probes require a Lean version".to_owned(),
        })?;
    // Import-closure scoping: one resolver shared across every planned pair so
    // each module's transitive closure digest is computed at most once.
    let closure_resolver = ModuleClosureResolver::for_workspace(&input.workspace.root);
    let context = ProbeKeyContext {
        lean_version,
        probe_version: &version.probe_version,
        closure_resolver: Some(&closure_resolver),
    };
    let plan = plan_probes(&input, context, &mut diagnostics);
    reporter.event(
        "semantic.probe.plan",
        Some(plan.planned.len() as u64),
        Some(input.settings.budget as u64),
        format!("planned {} semantic probe pairs", plan.planned.len()),
    );

    let mut evidence = plan.preflight_evidence;
    let mut missing = Vec::new();
    for planned_probe in plan.planned {
        if let Some(cached) = input.local_index.cached_probe(&planned_probe.cache_key)? {
            diagnostics.cached_hits += 1;
            record_probe_status(&mut diagnostics, &planned_probe.facts, ProbeStatus::Cached);
            increment_yield(
                &mut diagnostics.obligation_yield,
                planned_probe.obligation.semantic_kind(),
                SearchSemanticObligationStatus::Cached,
            );
            let semantic = semantic_evidence(&planned_probe, &cached);
            record_evidence_diagnostic(&semantic, &planned_probe, &mut diagnostics);
            evidence.insert(semantic.pair_id.clone(), semantic);
        } else {
            missing.push(planned_probe);
        }
    }
    debug!(
        cached_hits = diagnostics.cached_hits,
        missing = missing.len(),
        "probe plan resolved against cache"
    );
    if missing.is_empty() {
        return Ok(ProbeVerification { evidence, diagnostics });
    }

    // Import-once contract: derive one stable module set and one pair of
    // visibility flags from *all* missing pairs and reuse them for every chunk
    // (and every recursive split). Because each `probe` command then carries an
    // identical module signature, the Lean capability imports the (Mathlib-scale)
    // environment once per worker session and reuses it across chunks, instead of
    // re-importing per chunk — the fix for the probe memory blowup.
    let stable_modules = probe_modules_for(input.workspace, input.comparison_policy, &missing);
    let stable_include_private = input.include_private || missing.iter().any(|planned| planned.include_private);
    let stable_include_generated = input.include_generated || missing.iter().any(|planned| planned.include_generated);
    let stable = StableProbeInputs {
        modules: &stable_modules,
        include_private: stable_include_private,
        include_generated: stable_include_generated,
    };

    let total_missing = missing.len() as u64;
    let mut probed = 0_u64;
    for chunk in missing.chunks(input.settings.chunk_size) {
        run_probe_chunk(
            chunk,
            &stable,
            &input,
            &worker,
            reporter,
            &mut evidence,
            &mut diagnostics,
        )?;
        probed = probed.saturating_add(chunk.len() as u64);
        reporter.event(
            "semantic.probe.chunk",
            Some(probed),
            Some(total_missing),
            format!("probed {probed}/{total_missing} declaration pairs"),
        );
    }
    info!(probed = total_missing, "semantic verification complete");
    Ok(ProbeVerification { evidence, diagnostics })
}

#[derive(Debug, Clone)]
struct PlannedProbe {
    pair: ProbePair,
    cache_key: String,
    obligation: ProbeObligation,
    facts: ProbePlanningFacts,
    right_module: String,
    right_origin: String,
    left_module: String,
    left_origin: String,
    include_private: bool,
    include_generated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ProbeObligation {
    ExactTheorem,
    PermutedTheorem,
    Replacement,
    ReducibleDefinition,
    Specialization,
    LocalDuplicate,
}

impl ProbeObligation {
    fn semantic_kind(self) -> SearchSemanticObligationKind {
        match self {
            Self::ExactTheorem => SearchSemanticObligationKind::ExactTheorem,
            Self::PermutedTheorem => SearchSemanticObligationKind::PermutedTheorem,
            Self::Replacement => SearchSemanticObligationKind::Replacement,
            Self::ReducibleDefinition => SearchSemanticObligationKind::ReducibleDefinition,
            Self::Specialization => SearchSemanticObligationKind::Specialization,
            Self::LocalDuplicate => SearchSemanticObligationKind::LocalDuplicate,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ProbePlan {
    planned: Vec<PlannedProbe>,
    preflight_evidence: BTreeMap<String, SemanticEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbePlanningFacts {
    source_id: String,
    source_family: String,
    match_class: String,
    declaration_kind: String,
    risk: ProbeRisk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeRisk {
    Ordinary,
    HardNegativeRisk,
    ReducibleDefinitionRisk,
}

impl ProbeRisk {
    fn label(self) -> &'static str {
        match self {
            Self::Ordinary => "ordinary",
            Self::HardNegativeRisk => "hard-negative-risk",
            Self::ReducibleDefinitionRisk => "reducible-definition-risk",
        }
    }
}

#[derive(Debug, Clone, Default)]
struct ProbeQuotaState {
    by_source: HashMap<String, usize>,
    by_match_class: HashMap<String, usize>,
    by_declaration_kind: HashMap<String, usize>,
    by_risk: HashMap<&'static str, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeStatus {
    Planned,
    Cached,
    Worker,
    Verified,
    Rejected,
    Unavailable,
    SkippedByPolicy,
    SkippedByBudget,
    Timeout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeDecision {
    Worker(ProbeObligation),
    Unavailable(UnavailableReason),
}

impl ProbeDecision {
    fn order_key(self) -> ProbeObligation {
        match self {
            Self::Worker(obligation) => obligation,
            Self::Unavailable(_) => ProbeObligation::LocalDuplicate,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnavailableReason {
    MissingDeclaration,
    Unsupported,
    OpaqueOrUnreducible,
    Timeout,
    InternalError,
}

impl UnavailableReason {
    fn label(self) -> &'static str {
        match self {
            Self::MissingDeclaration => "missing-declaration",
            Self::Unsupported => "unsupported",
            Self::OpaqueOrUnreducible => "opaque-or-unreducible",
            Self::Timeout => "timeout",
            Self::InternalError => "internal-error",
        }
    }

    fn semantic_reason(self) -> SearchSemanticUnavailableReason {
        match self {
            Self::MissingDeclaration => SearchSemanticUnavailableReason::MissingDeclaration,
            Self::Unsupported => SearchSemanticUnavailableReason::Unsupported,
            Self::OpaqueOrUnreducible => SearchSemanticUnavailableReason::OpaqueOrUnreducible,
            Self::Timeout => SearchSemanticUnavailableReason::Timeout,
            Self::InternalError => SearchSemanticUnavailableReason::InternalError,
        }
    }
}

#[derive(Debug, Clone)]
struct DeclarationProbeSummary {
    origin: String,
    module: String,
    kind: String,
    visibility: String,
    generated: bool,
    importable: bool,
}

impl DeclarationProbeSummary {
    fn from_declaration(declaration: &HydratedDeclaration, policy: &ComparisonEvidencePolicy) -> Self {
        Self {
            origin: declaration.origin.clone(),
            module: declaration.module.clone(),
            kind: declaration.kind.clone(),
            visibility: declaration.visibility.clone(),
            generated: declaration.status_flags.iter().any(|flag| flag == "generated"),
            importable: probe_supported_origin(declaration, policy),
        }
    }

    fn theorem_like(&self) -> bool {
        matches!(self.kind.as_str(), "theorem" | "axiom")
    }

    fn definition_like(&self) -> bool {
        matches!(self.kind.as_str(), "def" | "abbrev")
    }

    fn probe_supported_kind(&self) -> bool {
        matches!(self.kind.as_str(), "theorem" | "axiom" | "def" | "abbrev")
    }

    fn needs_private_filter(&self) -> bool {
        self.visibility == "private"
    }
}

#[derive(Clone, Copy)]
struct ProbeKeyContext<'a> {
    lean_version: &'a str,
    probe_version: &'a str,
    closure_resolver: Option<&'a ModuleClosureResolver>,
}

fn plan_probes(
    input: &SemanticVerificationInput<'_>,
    context: ProbeKeyContext<'_>,
    diagnostics: &mut ProbeDiagnostics,
) -> ProbePlan {
    let groups = input
        .cheap_review
        .groups
        .iter()
        .map(|group| (group.pair_id.as_str(), group))
        .collect::<HashMap<_, _>>();
    let mut candidates = Vec::new();
    for set in input.candidate_sets {
        for candidate in &set.candidates {
            diagnostics.candidates_considered += 1;
            let Some(group) = groups.get(candidate.pair_id.as_str()) else {
                diagnostics.skipped_by_policy += 1;
                let facts = probe_planning_facts_without_group(&set.anchor, candidate);
                record_probe_status(diagnostics, &facts, ProbeStatus::SkippedByPolicy);
                continue;
            };
            let left = DeclarationProbeSummary::from_declaration(&set.anchor, input.comparison_policy);
            let right = DeclarationProbeSummary::from_declaration(&candidate.declaration, input.comparison_policy);
            if !eligible_for_policy(input.settings.policy, candidate, group) {
                diagnostics.skipped_by_policy += 1;
                let facts = probe_planning_facts(&left, &right, candidate, group, None);
                record_probe_status(diagnostics, &facts, ProbeStatus::SkippedByPolicy);
                continue;
            }
            if !left.importable || !right.importable {
                let facts =
                    probe_planning_facts(&left, &right, candidate, group, Some(ProbeObligation::LocalDuplicate));
                candidates.push((
                    set,
                    candidate,
                    *group,
                    ProbeDecision::Unavailable(UnavailableReason::MissingDeclaration),
                    left,
                    right,
                    facts,
                ));
                continue;
            }
            if !left.probe_supported_kind() || !right.probe_supported_kind() {
                let facts =
                    probe_planning_facts(&left, &right, candidate, group, Some(ProbeObligation::LocalDuplicate));
                candidates.push((
                    set,
                    candidate,
                    *group,
                    ProbeDecision::Unavailable(UnavailableReason::Unsupported),
                    left,
                    right,
                    facts,
                ));
                continue;
            }
            let Some(obligation) = probe_obligation(input.settings.policy, &left, &right, candidate, group) else {
                diagnostics.cheap_summary_rejects += 1;
                let facts = probe_planning_facts(&left, &right, candidate, group, None);
                record_probe_status(diagnostics, &facts, ProbeStatus::SkippedByPolicy);
                continue;
            };
            let facts = probe_planning_facts(&left, &right, candidate, group, Some(obligation));
            candidates.push((
                set,
                candidate,
                *group,
                ProbeDecision::Worker(obligation),
                left,
                right,
                facts,
            ));
        }
    }

    candidates.sort_by(|left, right| {
        left.3
            .order_key()
            .cmp(&right.3.order_key())
            .then_with(|| risk_order(left.6.risk).cmp(&risk_order(right.6.risk)))
            .then_with(|| left.6.source_family.cmp(&right.6.source_family))
            .then_with(|| left.2.review_priority.cmp(&right.2.review_priority))
            .then_with(|| left.2.confidence.cmp(&right.2.confidence))
            .then_with(|| {
                right
                    .1
                    .score
                    .partial_cmp(&left.1.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.1.pair_id.cmp(&right.1.pair_id))
    });

    let mut planned = Vec::new();
    let mut preflight_evidence = BTreeMap::new();
    let mut per_declaration = HashMap::<String, usize>::default();
    let mut quotas = ProbeQuotaState::default();
    let mut selected_count = 0usize;
    for (set, candidate, _, decision, left, right, facts) in candidates {
        if selected_count >= input.settings.budget {
            diagnostics.skipped_by_budget += 1;
            record_probe_status(diagnostics, &facts, ProbeStatus::SkippedByBudget);
            continue;
        }
        let count = per_declaration.entry(set.anchor.declaration_id.clone()).or_default();
        if *count >= input.settings.per_declaration_cap {
            diagnostics.skipped_by_budget += 1;
            record_probe_status(diagnostics, &facts, ProbeStatus::SkippedByBudget);
            continue;
        }
        if !quota_allows(input.settings, &facts, &quotas) {
            diagnostics.skipped_by_budget += 1;
            record_probe_status(diagnostics, &facts, ProbeStatus::SkippedByBudget);
            continue;
        }
        *count += 1;
        record_quota_use(&facts, &mut quotas);
        selected_count += 1;
        let pair = ProbePair {
            pair_id: candidate.pair_id.clone(),
            left_declaration_id: set.anchor.declaration_id.clone(),
            right_declaration_id: candidate.declaration.declaration_id.clone(),
        };
        match decision {
            ProbeDecision::Worker(obligation) => {
                record_planned_obligation(obligation, diagnostics);
                record_probe_status(diagnostics, &facts, ProbeStatus::Planned);
                let include_private =
                    input.include_private || left.needs_private_filter() || right.needs_private_filter();
                let include_generated = input.include_generated || left.generated || right.generated;
                planned.push(PlannedProbe {
                    cache_key: probe_cache_key(
                        &pair,
                        &set.anchor,
                        &candidate.declaration,
                        input.settings.policy,
                        obligation,
                        context,
                    ),
                    pair,
                    obligation,
                    facts,
                    right_module: right.module,
                    right_origin: right.origin,
                    left_module: left.module,
                    left_origin: left.origin,
                    include_private,
                    include_generated,
                });
            }
            ProbeDecision::Unavailable(reason) => {
                let synthetic = PlannedProbe {
                    cache_key: String::new(),
                    pair: pair.clone(),
                    obligation: ProbeObligation::LocalDuplicate,
                    facts,
                    right_module: right.module,
                    right_origin: right.origin,
                    left_module: left.module,
                    left_origin: left.origin,
                    include_private: false,
                    include_generated: false,
                };
                increment_yield(
                    &mut diagnostics.obligation_yield,
                    synthetic.obligation.semantic_kind(),
                    SearchSemanticObligationStatus::Planned,
                );
                record_probe_status(diagnostics, &synthetic.facts, ProbeStatus::Planned);
                let semantic = SemanticEvidence {
                    pair_id: pair.pair_id,
                    kind: EvidenceKind::Unavailable,
                    status: EvidenceStatus::Unavailable,
                    obligation: synthetic.obligation.semantic_kind(),
                    unavailable_reason: Some(reason.semantic_reason()),
                    summary: Some(reason.label().to_owned()),
                };
                record_unavailable_reason(reason, &synthetic, diagnostics);
                preflight_evidence.insert(semantic.pair_id.clone(), semantic);
            }
        }
    }
    diagnostics.planned_pairs = selected_count;
    ProbePlan {
        planned,
        preflight_evidence,
    }
}

/// Module set and visibility flags shared by every chunk of one probe run.
///
/// Holding these fixed across chunks (and recursive splits) is what lets the Lean
/// capability reuse a single imported environment instead of re-importing per
/// chunk; see the import-once note in `verify_candidate_probes`.
struct StableProbeInputs<'a> {
    modules: &'a [ModuleDescriptor],
    include_private: bool,
    include_generated: bool,
}

fn run_probe_chunk(
    chunk: &[PlannedProbe],
    stable: &StableProbeInputs<'_>,
    input: &SemanticVerificationInput<'_>,
    worker: &WorkerClient,
    reporter: &mut Reporter,
    evidence: &mut BTreeMap<String, SemanticEvidence>,
    diagnostics: &mut ProbeDiagnostics,
) -> Result<()> {
    diagnostics.worker_batches += 1;
    diagnostics.worker_pairs += chunk.len();
    for planned in chunk {
        record_probe_status(diagnostics, &planned.facts, ProbeStatus::Worker);
        increment_worker_pairs(&mut diagnostics.obligation_yield, planned.obligation.semantic_kind(), 1);
    }
    reporter.event(
        "semantic.probe.chunk",
        Some(diagnostics.worker_pairs as u64),
        Some(diagnostics.planned_pairs as u64),
        format!("probing {} candidate pairs", chunk.len()),
    );
    let pairs = chunk.iter().map(|planned| planned.pair.clone()).collect::<Vec<_>>();
    match worker.probe_batch(ProbeBatch {
        workspace_root: input.workspace.root.clone(),
        modules: stable.modules.to_vec(),
        include_private: stable.include_private,
        include_generated: stable.include_generated,
        pairs,
        max_pairs: Some(chunk.len() as u64),
        max_heartbeats: input.settings.max_heartbeats,
    }) {
        Ok(call) => {
            let by_pair = chunk
                .iter()
                .map(|planned| (planned.pair.pair_id.as_str(), planned))
                .collect::<HashMap<_, _>>();
            let entries = call
                .rows
                .iter()
                .filter_map(|result| {
                    by_pair.get(result.pair_id.as_str()).map(|planned| ProbeCacheEntry {
                        cache_key: planned.cache_key.clone(),
                        pair: planned.pair.clone(),
                        result: result.clone(),
                    })
                })
                .collect::<Vec<_>>();
            input.local_index.store_probes(&entries)?;
            for result in call.rows {
                if let Some(planned) = by_pair.get(result.pair_id.as_str()) {
                    let semantic = semantic_evidence(planned, &result);
                    record_evidence_diagnostic(&semantic, planned, diagnostics);
                    evidence.insert(semantic.pair_id.clone(), semantic);
                }
            }
            Ok(())
        }
        Err(error) if recoverable_probe_error(&error) && chunk.len() > 1 => {
            diagnostics.recovered_failures += 1;
            let midpoint = chunk.len() / 2;
            run_probe_chunk(
                &chunk[..midpoint],
                stable,
                input,
                worker,
                reporter,
                evidence,
                diagnostics,
            )?;
            run_probe_chunk(
                &chunk[midpoint..],
                stable,
                input,
                worker,
                reporter,
                evidence,
                diagnostics,
            )
        }
        Err(error) if recoverable_probe_error(&error) => {
            diagnostics.recovered_failures += 1;
            let planned = &chunk[0];
            let result = unavailable_probe_result(&planned.pair, &error);
            input.local_index.store_probes(&[ProbeCacheEntry {
                cache_key: planned.cache_key.clone(),
                pair: planned.pair.clone(),
                result: result.clone(),
            }])?;
            let semantic = semantic_evidence(planned, &result);
            record_evidence_diagnostic(&semantic, planned, diagnostics);
            evidence.insert(semantic.pair_id.clone(), semantic);
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn probe_modules_for(
    workspace: &ResolvedWorkspace,
    comparison_policy: &ComparisonEvidencePolicy,
    chunk: &[PlannedProbe],
) -> Vec<ModuleDescriptor> {
    let workspace_modules = workspace
        .source_files
        .iter()
        .map(|source| (source.module.as_str(), source))
        .collect::<HashMap<_, _>>();

    let mut modules = Vec::new();
    let mut seen = HashSet::default();
    for planned in chunk {
        for (origin, module) in [
            (planned.left_origin.as_str(), planned.left_module.as_str()),
            (planned.right_origin.as_str(), planned.right_module.as_str()),
        ] {
            if !seen.insert((origin.to_owned(), module.to_owned())) {
                continue;
            }
            if origin == "workspace" {
                if workspace_modules.contains_key(module) {
                    modules.push(ModuleDescriptor {
                        module: module.to_owned(),
                        origin: "workspace".to_owned(),
                        source_root: None,
                    });
                }
            } else if let Some(descriptor) = comparison_policy.probe_module(origin, module) {
                modules.push(descriptor);
            }
        }
    }
    modules.sort_by(|left, right| {
        left.origin
            .cmp(&right.origin)
            .then_with(|| left.module.cmp(&right.module))
    });
    modules
}

fn eligible_for_policy(
    policy: ProbePolicy,
    candidate: &RetrievedCandidate,
    group: &crate::ranking::RankedGroup,
) -> bool {
    if policy == ProbePolicy::Broad {
        return true;
    }
    if group.blockers.iter().any(|blocker| {
        matches!(
            blocker.as_str(),
            "generated-declaration" | "broad-head-only" | "weak-feature-overlap"
        )
    }) {
        return false;
    }
    if strong_static_evidence(candidate) {
        return true;
    }
    if matches!(
        group.relation,
        ReviewRelation::ExactStatement | ReviewRelation::PermutedStatement | ReviewRelation::ConnectiveEquivalent
    ) {
        return true;
    }
    matches!(
        group.recommended_action,
        ReviewAction::AlreadyInMathlib | ReviewAction::ReplaceLocalUses | ReviewAction::LocalAlias
    ) && matches!(group.confidence, ConfidenceTier::High | ConfidenceTier::Medium)
        && group.review_priority <= ReviewPriority::Medium
}

fn probe_planning_facts_without_group(
    anchor: &HydratedDeclaration,
    candidate: &RetrievedCandidate,
) -> ProbePlanningFacts {
    let (source_id, source_family) = primary_candidate_source(candidate);
    ProbePlanningFacts {
        source_id,
        source_family,
        match_class: "unranked".to_owned(),
        declaration_kind: declaration_kind_pair(&anchor.kind, &candidate.declaration.kind),
        risk: ProbeRisk::Ordinary,
    }
}

fn probe_planning_facts(
    left: &DeclarationProbeSummary,
    right: &DeclarationProbeSummary,
    candidate: &RetrievedCandidate,
    group: &crate::ranking::RankedGroup,
    obligation: Option<ProbeObligation>,
) -> ProbePlanningFacts {
    let (source_id, source_family) = primary_candidate_source(candidate);
    let match_class = obligation
        .map(|obligation| obligation_label(obligation).to_owned())
        .unwrap_or_else(|| review_match_class(group, left, right).to_owned());
    let declaration_kind = declaration_kind_pair(&left.kind, &right.kind);
    let risk = if group.blockers.iter().any(|blocker| {
        matches!(
            blocker.as_str(),
            "generated-declaration" | "broad-head-only" | "weak-feature-overlap"
        )
    }) {
        ProbeRisk::HardNegativeRisk
    } else if match_class == "reducible-definition" || left.definition_like() && right.definition_like() {
        ProbeRisk::ReducibleDefinitionRisk
    } else {
        ProbeRisk::Ordinary
    };

    ProbePlanningFacts {
        source_id,
        source_family,
        match_class,
        declaration_kind,
        risk,
    }
}

fn review_match_class(
    group: &crate::ranking::RankedGroup,
    left: &DeclarationProbeSummary,
    right: &DeclarationProbeSummary,
) -> &'static str {
    match group.relation {
        ReviewRelation::ExactStatement => "exact-theorem",
        ReviewRelation::PermutedStatement => "permuted-theorem",
        ReviewRelation::ConnectiveEquivalent => "replacement",
        ReviewRelation::Specialization => "specialization",
        ReviewRelation::SourceClone => "source-clone",
        ReviewRelation::SubsumptionCandidate => "subsumption-candidate",
        ReviewRelation::NearStatement if left.definition_like() && right.definition_like() => "reducible-definition",
        ReviewRelation::NearStatement => "near-statement",
    }
}

fn primary_candidate_source(candidate: &RetrievedCandidate) -> (String, String) {
    let source = candidate
        .source_evidence
        .iter()
        .find(|source| source.source_family == CandidateSourceFamily::LeanSemantic)
        .or_else(|| candidate.source_evidence.first());
    if let Some(source) = source {
        (
            source.source_id.clone(),
            candidate_source_family_label(source.source_family).to_owned(),
        )
    } else {
        ("symbolic-retrieval".to_owned(), "symbolic".to_owned())
    }
}

fn candidate_source_family_label(family: CandidateSourceFamily) -> &'static str {
    match family {
        CandidateSourceFamily::Symbolic => "symbolic",
        CandidateSourceFamily::LeanSemantic => "lean-semantic",
    }
}

fn declaration_kind_pair(left: &str, right: &str) -> String {
    if left <= right {
        format!("{left}+{right}")
    } else {
        format!("{right}+{left}")
    }
}

fn risk_order(risk: ProbeRisk) -> usize {
    match risk {
        ProbeRisk::Ordinary => 0,
        ProbeRisk::ReducibleDefinitionRisk => 1,
        ProbeRisk::HardNegativeRisk => 2,
    }
}

fn quota_allows(settings: ProbeSettings, facts: &ProbePlanningFacts, quotas: &ProbeQuotaState) -> bool {
    if settings.policy == ProbePolicy::Broad {
        return true;
    }
    let budget = settings.budget.max(1);
    let source_count = quotas.by_source.get(&facts.source_id).copied().unwrap_or_default();
    let match_count = quotas
        .by_match_class
        .get(&facts.match_class)
        .copied()
        .unwrap_or_default();
    let kind_count = quotas
        .by_declaration_kind
        .get(&facts.declaration_kind)
        .copied()
        .unwrap_or_default();
    let risk_count = quotas.by_risk.get(facts.risk.label()).copied().unwrap_or_default();

    source_count < budget
        && match_count < match_class_quota(budget, &facts.match_class)
        && kind_count < declaration_kind_quota(budget, &facts.declaration_kind)
        && risk_count < risk_quota(budget, facts.risk)
}

fn record_quota_use(facts: &ProbePlanningFacts, quotas: &mut ProbeQuotaState) {
    *quotas.by_source.entry(facts.source_id.clone()).or_default() += 1;
    *quotas.by_match_class.entry(facts.match_class.clone()).or_default() += 1;
    *quotas
        .by_declaration_kind
        .entry(facts.declaration_kind.clone())
        .or_default() += 1;
    *quotas.by_risk.entry(facts.risk.label()).or_default() += 1;
}

fn match_class_quota(budget: usize, match_class: &str) -> usize {
    match match_class {
        "reducible-definition" => percentage_quota(budget, REDUCIBLE_DEFINITION_BUDGET_PERCENT),
        "local-duplicate" => percentage_quota(budget, LOCAL_DUPLICATE_BUDGET_PERCENT),
        _ => budget,
    }
}

fn declaration_kind_quota(budget: usize, kind_pair: &str) -> usize {
    if kind_pair == "abbrev+abbrev" || kind_pair == "abbrev+def" || kind_pair == "def+def" {
        percentage_quota(budget, REDUCIBLE_DEFINITION_BUDGET_PERCENT)
    } else {
        budget
    }
}

fn risk_quota(budget: usize, risk: ProbeRisk) -> usize {
    match risk {
        ProbeRisk::Ordinary => budget,
        ProbeRisk::ReducibleDefinitionRisk => percentage_quota(budget, REDUCIBLE_DEFINITION_BUDGET_PERCENT),
        ProbeRisk::HardNegativeRisk => percentage_quota(budget, HIGH_RISK_BUDGET_PERCENT),
    }
}

fn percentage_quota(budget: usize, percent: usize) -> usize {
    ((budget * percent).div_ceil(100)).max(1).min(budget)
}

fn probe_obligation(
    policy: ProbePolicy,
    anchor: &DeclarationProbeSummary,
    right: &DeclarationProbeSummary,
    candidate: &RetrievedCandidate,
    group: &crate::ranking::RankedGroup,
) -> Option<ProbeObligation> {
    if anchor.theorem_like() && right.theorem_like() {
        if has_contribution(candidate, "statement-fingerprint") {
            return Some(ProbeObligation::ExactTheorem);
        }
        if has_contribution(candidate, "safe-permutation-fingerprint") {
            return Some(ProbeObligation::PermutedTheorem);
        }
        if matches!(group.relation, ReviewRelation::Specialization)
            || has_contribution(candidate, "conclusion-fingerprint")
        {
            return Some(ProbeObligation::Specialization);
        }
        if has_contribution(candidate, "connective-fingerprint") {
            return Some(ProbeObligation::Replacement);
        }
    }
    if anchor.definition_like() && right.definition_like() && strong_static_evidence(candidate) {
        return Some(ProbeObligation::ReducibleDefinition);
    }
    (policy == ProbePolicy::Broad).then_some(ProbeObligation::LocalDuplicate)
}

fn strong_static_evidence(candidate: &RetrievedCandidate) -> bool {
    if !matches!(
        candidate.declaration.kind.as_str(),
        "theorem" | "axiom" | "def" | "abbrev"
    ) {
        return false;
    }
    candidate.explanation.contributions.iter().any(|contribution| {
        matches!(
            contribution.kind.as_str(),
            "statement-fingerprint" | "safe-permutation-fingerprint" | "connective-fingerprint"
        )
    })
}

fn probe_supported_origin(declaration: &HydratedDeclaration, policy: &ComparisonEvidencePolicy) -> bool {
    declaration.origin == "workspace" || policy.probe_module(&declaration.origin, &declaration.module).is_some()
}

fn has_contribution(candidate: &RetrievedCandidate, kind: &str) -> bool {
    candidate
        .explanation
        .contributions
        .iter()
        .any(|contribution| contribution.kind == kind)
}

fn recoverable_probe_error(error: &WorkerError) -> bool {
    match error {
        WorkerError::WorkerDiagnostic { diagnostics } | WorkerError::EofBeforeComplete { diagnostics } => {
            diagnostics.iter().any(|diagnostic| {
                diagnostic.code.contains("internal")
                    || diagnostic.message.contains("declaration processing failed")
                    || diagnostic.message.contains("heartbeat")
                    || diagnostic.message.contains("timeout")
                    || diagnostic.message.contains("maximum number of heartbeats")
            }) && diagnostics.iter().all(|diagnostic| !diagnostic.code.contains("import"))
        }
        WorkerError::Timeout { .. } | WorkerError::NonZeroExit { .. } => true,
        WorkerError::Protocol { .. } | WorkerError::Cancelled | WorkerError::InvalidJsonLine { .. } => false,
        WorkerError::Io { .. } | WorkerError::BuildFailed { .. } | WorkerError::NotProvisioned { .. } => false,
    }
}

fn unavailable_probe_result(pair: &ProbePair, error: &WorkerError) -> ProbeResult {
    ProbeResult {
        pair_id: pair.pair_id.clone(),
        left_declaration_id: pair.left_declaration_id.clone(),
        right_declaration_id: pair.right_declaration_id.clone(),
        status: "unavailable".to_owned(),
        same_statement: false,
        same_up_to_safe_reordering: false,
        connective_equivalent: false,
        specializes_left_to_right: false,
        specializes_right_to_left: false,
        mutual_implication_shape: false,
        same_reducible_definition: false,
        message: Some(format!(
            "{}: probe isolated after worker failure: {error}",
            worker_error_reason(error).label()
        )),
    }
}

fn worker_error_reason(error: &WorkerError) -> UnavailableReason {
    let text = error.to_string();
    if text.contains("heartbeat") || text.contains("timeout") || text.contains("maximum number of heartbeats") {
        UnavailableReason::Timeout
    } else if text.contains("not available") || text.contains("missing") {
        UnavailableReason::MissingDeclaration
    } else {
        UnavailableReason::InternalError
    }
}

fn unavailable_reason_from_summary(summary: Option<&str>) -> Option<SearchSemanticUnavailableReason> {
    let summary = summary.unwrap_or_default();
    if summary.contains("missing-declaration") || summary.contains("not available") || summary.contains("missing") {
        Some(SearchSemanticUnavailableReason::MissingDeclaration)
    } else if summary.contains("heartbeat") || summary.contains("timeout") {
        Some(SearchSemanticUnavailableReason::Timeout)
    } else if summary.contains("supports")
        || summary.contains("opaque")
        || summary.contains("unavailable")
        || summary.contains("reducible probe guard")
        || summary.contains("definition body")
    {
        Some(SearchSemanticUnavailableReason::OpaqueOrUnreducible)
    } else if summary.is_empty() {
        None
    } else {
        Some(SearchSemanticUnavailableReason::InternalError)
    }
}

fn semantic_evidence(planned: &PlannedProbe, result: &ProbeResult) -> SemanticEvidence {
    if result.status != "ok" {
        return SemanticEvidence {
            pair_id: result.pair_id.clone(),
            kind: EvidenceKind::Unavailable,
            status: EvidenceStatus::Unavailable,
            obligation: planned.obligation.semantic_kind(),
            unavailable_reason: unavailable_reason_from_summary(result.message.as_deref()),
            summary: result
                .message
                .clone()
                .or_else(|| Some(format!("probe status {}", result.status))),
        };
    }
    match planned.obligation {
        ProbeObligation::ExactTheorem if result.same_statement => verified(result, EvidenceKind::ExactTheorem),
        ProbeObligation::PermutedTheorem if result.same_up_to_safe_reordering || result.same_statement => {
            verified(result, EvidenceKind::PermutedTheorem)
        }
        ProbeObligation::Replacement
            if result.connective_equivalent || result.mutual_implication_shape || result.same_statement =>
        {
            verified(result, EvidenceKind::Replacement)
        }
        ProbeObligation::ReducibleDefinition if result.same_reducible_definition => {
            verified(result, EvidenceKind::ReducibleDefinition)
        }
        ProbeObligation::Specialization
            if result.specializes_left_to_right || result.specializes_right_to_left || result.same_statement =>
        {
            verified(result, EvidenceKind::Specialization)
        }
        ProbeObligation::LocalDuplicate
            if result.same_statement
                || result.same_up_to_safe_reordering
                || result.same_reducible_definition
                || result.mutual_implication_shape =>
        {
            verified(result, EvidenceKind::LocalDuplicate)
        }
        _ => SemanticEvidence::rejected(
            result.pair_id.clone(),
            obligation_evidence_kind(planned.obligation),
            "Lean probe did not verify the planned obligation",
        ),
    }
}

fn verified(result: &ProbeResult, kind: EvidenceKind) -> SemanticEvidence {
    SemanticEvidence {
        pair_id: result.pair_id.clone(),
        kind,
        status: EvidenceStatus::Verified,
        obligation: evidence_kind_obligation(kind),
        unavailable_reason: None,
        summary: result.message.clone(),
    }
}

fn evidence_kind_obligation(kind: EvidenceKind) -> SearchSemanticObligationKind {
    match kind {
        EvidenceKind::ExactTheorem => SearchSemanticObligationKind::ExactTheorem,
        EvidenceKind::PermutedTheorem => SearchSemanticObligationKind::PermutedTheorem,
        EvidenceKind::Replacement => SearchSemanticObligationKind::Replacement,
        EvidenceKind::ReducibleDefinition => SearchSemanticObligationKind::ReducibleDefinition,
        EvidenceKind::Specialization => SearchSemanticObligationKind::Specialization,
        EvidenceKind::LocalDuplicate | EvidenceKind::Unavailable => SearchSemanticObligationKind::LocalDuplicate,
    }
}

fn obligation_evidence_kind(obligation: ProbeObligation) -> EvidenceKind {
    match obligation {
        ProbeObligation::ExactTheorem => EvidenceKind::ExactTheorem,
        ProbeObligation::PermutedTheorem => EvidenceKind::PermutedTheorem,
        ProbeObligation::Replacement => EvidenceKind::Replacement,
        ProbeObligation::ReducibleDefinition => EvidenceKind::ReducibleDefinition,
        ProbeObligation::Specialization => EvidenceKind::Specialization,
        ProbeObligation::LocalDuplicate => EvidenceKind::LocalDuplicate,
    }
}

fn record_planned_obligation(obligation: ProbeObligation, diagnostics: &mut ProbeDiagnostics) {
    increment_yield(
        &mut diagnostics.obligation_yield,
        obligation.semantic_kind(),
        SearchSemanticObligationStatus::Planned,
    );
    match obligation {
        ProbeObligation::ExactTheorem => diagnostics.planned_exact_theorem += 1,
        ProbeObligation::PermutedTheorem => diagnostics.planned_permuted_theorem += 1,
        ProbeObligation::Replacement => diagnostics.planned_replacement += 1,
        ProbeObligation::ReducibleDefinition => diagnostics.planned_reducible_definition += 1,
        ProbeObligation::Specialization => diagnostics.planned_specialization += 1,
        ProbeObligation::LocalDuplicate => diagnostics.planned_local_duplicate += 1,
    }
}

fn record_evidence_diagnostic(evidence: &SemanticEvidence, planned: &PlannedProbe, diagnostics: &mut ProbeDiagnostics) {
    match evidence.status {
        EvidenceStatus::Verified => {
            diagnostics.verified_results += 1;
            record_probe_status(diagnostics, &planned.facts, ProbeStatus::Verified);
            increment_yield(
                &mut diagnostics.obligation_yield,
                planned.obligation.semantic_kind(),
                SearchSemanticObligationStatus::Verified,
            );
        }
        EvidenceStatus::Rejected => {
            diagnostics.rejected_results += 1;
            record_probe_status(diagnostics, &planned.facts, ProbeStatus::Rejected);
            increment_yield(
                &mut diagnostics.obligation_yield,
                planned.obligation.semantic_kind(),
                SearchSemanticObligationStatus::Rejected,
            );
        }
        EvidenceStatus::Unavailable => {
            let summary = evidence.summary.as_deref().unwrap_or_default();
            let reason = if summary.contains("missing-declaration")
                || summary.contains("not available")
                || summary.contains("missing")
            {
                UnavailableReason::MissingDeclaration
            } else if summary.contains("heartbeat") || summary.contains("timeout") {
                UnavailableReason::Timeout
            } else if summary.contains("supports")
                || summary.contains("opaque")
                || summary.contains("unavailable")
                || summary.contains("reducible probe guard")
                || summary.contains("definition body")
            {
                UnavailableReason::OpaqueOrUnreducible
            } else {
                UnavailableReason::InternalError
            };
            record_unavailable_reason(reason, planned, diagnostics);
        }
    }
}

fn record_unavailable_reason(reason: UnavailableReason, planned: &PlannedProbe, diagnostics: &mut ProbeDiagnostics) {
    diagnostics.unavailable_results += 1;
    record_probe_status(diagnostics, &planned.facts, ProbeStatus::Unavailable);
    if reason == UnavailableReason::Timeout {
        record_probe_status(diagnostics, &planned.facts, ProbeStatus::Timeout);
    }
    increment_yield(
        &mut diagnostics.obligation_yield,
        planned.obligation.semantic_kind(),
        SearchSemanticObligationStatus::Unavailable,
    );
    match reason {
        UnavailableReason::MissingDeclaration => diagnostics.unavailable_missing += 1,
        UnavailableReason::Unsupported | UnavailableReason::OpaqueOrUnreducible => {
            diagnostics.unavailable_unsupported += 1;
        }
        UnavailableReason::Timeout => diagnostics.unavailable_timeout += 1,
        UnavailableReason::InternalError => diagnostics.unavailable_internal += 1,
    }
    increment(&mut diagnostics.unavailable_by_reason, reason.label());
    increment(
        &mut diagnostics.unavailable_by_obligation,
        obligation_label(planned.obligation),
    );
    increment(
        &mut diagnostics.unavailable_by_module,
        &format!("{}:{}", planned.left_origin, planned.left_module),
    );
    increment(
        &mut diagnostics.unavailable_by_module,
        &format!("{}:{}", planned.right_origin, planned.right_module),
    );
    increment(&mut diagnostics.unavailable_by_origin, &planned.left_origin);
    increment(&mut diagnostics.unavailable_by_origin, &planned.right_origin);
}

fn record_probe_status(diagnostics: &mut ProbeDiagnostics, facts: &ProbePlanningFacts, status: ProbeStatus) {
    record_probe_status_for_key(&mut diagnostics.status_by_source, &facts.source_id, status);
    record_probe_status_for_key(&mut diagnostics.status_by_match_class, &facts.match_class, status);
}

fn record_probe_status_for_key(map: &mut BTreeMap<String, ProbeStatusBreakdown>, key: &str, status: ProbeStatus) {
    let item = map.entry(key.to_owned()).or_default();
    match status {
        ProbeStatus::Planned => item.planned += 1,
        ProbeStatus::Cached => item.cached += 1,
        ProbeStatus::Worker => item.worker += 1,
        ProbeStatus::Verified => item.verified += 1,
        ProbeStatus::Rejected => item.rejected += 1,
        ProbeStatus::Unavailable => item.unavailable += 1,
        ProbeStatus::SkippedByPolicy => item.skipped_by_policy += 1,
        ProbeStatus::SkippedByBudget => item.skipped_by_budget += 1,
        ProbeStatus::Timeout => item.timeout += 1,
    }
}

fn increment(map: &mut BTreeMap<String, usize>, key: &str) {
    *map.entry(key.to_owned()).or_insert(0) += 1;
}

fn increment_yield(
    yields: &mut Vec<SearchSemanticObligationYield>,
    kind: SearchSemanticObligationKind,
    status: SearchSemanticObligationStatus,
) {
    let item = yield_for(yields, kind);
    match status {
        SearchSemanticObligationStatus::Planned => item.planned += 1,
        SearchSemanticObligationStatus::Verified => item.verified += 1,
        SearchSemanticObligationStatus::Rejected => item.rejected += 1,
        SearchSemanticObligationStatus::Unavailable => item.unavailable += 1,
        SearchSemanticObligationStatus::Cached => item.cached += 1,
    }
}

fn increment_worker_pairs(
    yields: &mut Vec<SearchSemanticObligationYield>,
    kind: SearchSemanticObligationKind,
    count: usize,
) {
    yield_for(yields, kind).worker_pairs += count;
}

fn yield_for(
    yields: &mut Vec<SearchSemanticObligationYield>,
    kind: SearchSemanticObligationKind,
) -> &mut SearchSemanticObligationYield {
    if let Some(index) = yields.iter().position(|item| item.kind == kind) {
        return &mut yields[index];
    }
    yields.push(SearchSemanticObligationYield {
        kind,
        ..SearchSemanticObligationYield::default()
    });
    yields.last_mut().expect("yield was just pushed")
}

fn probe_policy_label(policy: ProbePolicy) -> &'static str {
    match policy {
        ProbePolicy::Actionable => "actionable",
        ProbePolicy::Broad => "broad",
    }
}

fn probe_cache_key(
    pair: &ProbePair,
    left: &HydratedDeclaration,
    right: &HydratedDeclaration,
    policy: ProbePolicy,
    obligation: ProbeObligation,
    context: ProbeKeyContext<'_>,
) -> String {
    let payload = serde_json::json!({
        "cache_version": PROBE_CACHE_VERSION,
        "lean_version": context.lean_version,
        "probe_version": context.probe_version,
        "policy_version": PROBE_POLICY_VERSION,
        "policy": probe_policy_label(policy),
        "obligation": obligation_label(obligation),
        "pair": pair,
        "left": declaration_cache_facts(left, context.closure_resolver),
        "right": declaration_cache_facts(right, context.closure_resolver),
    });
    let encoded = serde_json::to_vec(&payload).expect("probe cache key ingredients serialize");
    let digest = Sha256::digest(encoded);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Digest of the declaration content a probe verdict can depend on: kind,
/// visibility, modifiers, statement, and definition body summary — the columns
/// the index already persists.
fn declaration_content_digest(declaration: &HydratedDeclaration) -> String {
    let payload = serde_json::json!({
        "kind": declaration.kind,
        "visibility": declaration.visibility,
        "modifiers": declaration.modifiers,
        "statement_text": declaration.statement_text,
        "definition_body_summary": declaration.definition_body_summary,
    });
    let encoded = serde_json::to_vec(&payload).expect("declaration content digest ingredients serialize");
    let digest = Sha256::digest(encoded);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn obligation_label(obligation: ProbeObligation) -> &'static str {
    obligation.semantic_kind().label()
}

fn declaration_cache_facts(
    declaration: &HydratedDeclaration,
    closure_resolver: Option<&ModuleClosureResolver>,
) -> serde_json::Value {
    // Scope the key to what a probe verdict can actually reach: the two
    // declarations' content plus the transitive import closures of their
    // modules. Editing a file outside both closures leaves the key unchanged,
    // so cached verdicts survive unrelated edits (design C in
    // `docs/architecture/probe-cache-scoping.md`). Without a resolver (unit
    // tests) the closure degrades to a constant and scoping is content-only.
    let closure_digest = closure_resolver.map_or_else(
        || "unscoped".to_owned(),
        |resolver| resolver.closure_digest(&declaration.module),
    );
    serde_json::json!({
        "declaration_id": declaration.declaration_id,
        "feature_version": declaration.feature_version,
        "fingerprints": declaration.fingerprints,
        "binder_count": declaration.binder_count,
        "kind": declaration.kind,
        "content_digest": declaration_content_digest(declaration),
        "closure_digest": closure_digest,
    })
}

#[cfg(test)]
mod tests {
    use super::{ProbeSettings, SemanticVerificationInput, VerificationIndex, candidate_sets_for_review, plan_probes};
    use crate::ProbePolicy;
    use crate::ranking::{RankingInput, RankingProfile, rank_candidates};
    use crate::retrieval::{CandidateExplanation, CandidateSet, KeyContribution, RetrievedCandidate};
    use crate::source_refs::SourceFacts;
    use lean_dup_index::{ComparisonEvidenceMode, ComparisonEvidencePolicy};
    use lean_dup_index::{DeclarationHandle, HydratedDeclaration};
    use lean_dup_project::ResolvedWorkspace;
    use lean_dup_worker::Fingerprints;

    const TEST_CONTEXT: super::ProbeKeyContext<'static> = super::ProbeKeyContext {
        lean_version: "Lean 4.37.0",
        probe_version: "probe.semantic.v1",
        closure_resolver: None,
    };

    #[test]
    fn mathlib_review_shape_drops_feature_only_candidates() {
        let anchor = declaration("workspace:Tiny:Tiny.local", "workspace", "Tiny.local");
        let exact = candidate(
            declaration("mathlib:Mathlib:Mathlib.exact", "mathlib", "Mathlib.exact"),
            "statement-fingerprint",
            100.0,
        );
        let broad = candidate(
            declaration("mathlib:Mathlib:Mathlib.broad", "mathlib", "Mathlib.broad"),
            "role-feature",
            12.0,
        );
        let shaped = candidate_sets_for_review(
            &[CandidateSet {
                anchor,
                candidates: vec![exact.clone(), broad],
            }],
            true,
            false,
        );

        assert_eq!(shaped[0].candidates, vec![exact]);
    }

    #[test]
    fn default_review_shape_drops_internal_feature_only_candidates() {
        let anchor = declaration("workspace:Tiny:Tiny.local", "workspace", "Tiny.local");
        let exact = candidate(
            declaration("workspace:Tiny:Tiny.exact", "workspace", "Tiny.exact"),
            "statement-fingerprint",
            100.0,
        );
        let broad = candidate(
            declaration("workspace:Tiny:Tiny.broad", "workspace", "Tiny.broad"),
            "role-feature",
            12.0,
        );
        let shaped = candidate_sets_for_review(
            &[CandidateSet {
                anchor,
                candidates: vec![exact.clone(), broad],
            }],
            false,
            false,
        );

        assert_eq!(shaped[0].candidates, vec![exact]);
    }

    #[test]
    fn internal_review_shape_uses_actionable_candidate_narrowing() {
        let anchor = declaration("workspace:Tiny:Tiny.local", "workspace", "Tiny.local");
        let exact = candidate(
            declaration("workspace:Tiny:Tiny.exact", "workspace", "Tiny.exact"),
            "statement-fingerprint",
            100.0,
        );
        let broad = candidate(
            declaration("workspace:Tiny:Tiny.broad", "workspace", "Tiny.broad"),
            "role-feature",
            40.0,
        );
        let shaped = candidate_sets_for_review(
            &[CandidateSet {
                anchor,
                candidates: vec![exact.clone(), broad],
            }],
            false,
            false,
        );

        assert_eq!(shaped[0].candidates, vec![exact]);
    }

    #[test]
    fn broad_policy_restores_feature_only_probe_candidates() {
        let anchor = declaration("workspace:Tiny:Tiny.local", "workspace", "Tiny.local");
        let candidate = candidate(
            declaration("mathlib:Mathlib:Mathlib.broad", "mathlib", "Mathlib.broad"),
            "role-feature",
            40.0,
        );
        let candidate_sets = vec![CandidateSet {
            anchor,
            candidates: vec![candidate],
        }];
        let policy = proof_grade_mathlib_policy();
        let review = rank_candidates(RankingInput {
            candidate_sets: &candidate_sets,
            semantic_evidence: &std::collections::BTreeMap::new(),
            source_facts: &SourceFacts::empty(),
            profile: RankingProfile::default(),
            comparison_policy: &policy,
        });
        let mut diagnostics = super::ProbeDiagnostics::default();
        let index = empty_index();
        let input = SemanticVerificationInput {
            candidate_sets: &candidate_sets,
            cheap_review: &review,
            local_index: VerificationIndex::new(&index),
            workspace: &workspace(),
            comparison_policy: &policy,
            enabled: true,
            include_private: true,
            include_generated: false,
            worker: None,
            settings: ProbeSettings {
                policy: ProbePolicy::Broad,
                budget: 10,
                per_declaration_cap: 2,
                chunk_size: 16,
                max_heartbeats: None,
            },
        };

        assert_eq!(plan_probes(&input, TEST_CONTEXT, &mut diagnostics).planned.len(), 1);
        assert_eq!(
            diagnostics
                .status_by_match_class
                .get("local-duplicate")
                .map(|item| item.planned),
            Some(1)
        );
    }

    #[test]
    fn actionable_policy_enforces_budget_and_per_declaration_cap() {
        let anchor = declaration("workspace:Tiny:Tiny.local", "workspace", "Tiny.local");
        let candidates = (0..3)
            .map(|index| {
                candidate(
                    declaration(
                        &format!("mathlib:Mathlib:Mathlib.exact{index}"),
                        "mathlib",
                        &format!("Mathlib.exact{index}"),
                    ),
                    "statement-fingerprint",
                    100.0 - index as f64,
                )
            })
            .collect::<Vec<_>>();
        let candidate_sets = vec![CandidateSet { anchor, candidates }];
        let policy = proof_grade_mathlib_policy();
        let review = rank_candidates(RankingInput {
            candidate_sets: &candidate_sets,
            semantic_evidence: &std::collections::BTreeMap::new(),
            source_facts: &SourceFacts::empty(),
            profile: RankingProfile::default(),
            comparison_policy: &policy,
        });
        let mut diagnostics = super::ProbeDiagnostics::default();
        let index = empty_index();
        let input = SemanticVerificationInput {
            candidate_sets: &candidate_sets,
            cheap_review: &review,
            local_index: VerificationIndex::new(&index),
            workspace: &workspace(),
            comparison_policy: &policy,
            enabled: true,
            include_private: true,
            include_generated: false,
            worker: None,
            settings: ProbeSettings {
                policy: ProbePolicy::Actionable,
                budget: 10,
                per_declaration_cap: 2,
                chunk_size: 16,
                max_heartbeats: None,
            },
        };

        assert_eq!(plan_probes(&input, TEST_CONTEXT, &mut diagnostics).planned.len(), 2);
        assert_eq!(diagnostics.skipped_by_budget, 1);
        assert_eq!(
            diagnostics
                .status_by_match_class
                .get("exact-theorem")
                .map(|item| (item.planned, item.skipped_by_budget)),
            Some((2, 1))
        );
    }

    #[test]
    fn actionable_policy_allocates_bounded_budget_by_obligation_risk() {
        let theorem_anchor = declaration("workspace:Tiny:Tiny.theorem", "workspace", "Tiny.theorem");
        let theorem_candidates = (0..3)
            .map(|index| {
                candidate(
                    declaration(
                        &format!("mathlib:Mathlib:Mathlib.exact{index}"),
                        "mathlib",
                        &format!("Mathlib.exact{index}"),
                    ),
                    "statement-fingerprint",
                    100.0 - index as f64,
                )
            })
            .collect::<Vec<_>>();
        let mut def_anchor = declaration("workspace:Tiny:Tiny.def", "workspace", "Tiny.def");
        def_anchor.kind = "def".to_owned();
        let def_candidates = (0..10)
            .map(|index| {
                let mut declaration = declaration(
                    &format!("mathlib:Mathlib:Mathlib.def{index}"),
                    "mathlib",
                    &format!("Mathlib.def{index}"),
                );
                declaration.kind = "def".to_owned();
                candidate(declaration, "statement-fingerprint", 90.0 - index as f64)
            })
            .collect::<Vec<_>>();
        let candidate_sets = vec![
            CandidateSet {
                anchor: theorem_anchor,
                candidates: theorem_candidates,
            },
            CandidateSet {
                anchor: def_anchor,
                candidates: def_candidates,
            },
        ];
        let policy = proof_grade_mathlib_policy();
        let review = rank_candidates(RankingInput {
            candidate_sets: &candidate_sets,
            semantic_evidence: &std::collections::BTreeMap::new(),
            source_facts: &SourceFacts::empty(),
            profile: RankingProfile::default(),
            comparison_policy: &policy,
        });
        let mut diagnostics = super::ProbeDiagnostics::default();
        let index = empty_index();
        let input = SemanticVerificationInput {
            candidate_sets: &candidate_sets,
            cheap_review: &review,
            local_index: VerificationIndex::new(&index),
            workspace: &workspace(),
            comparison_policy: &policy,
            enabled: true,
            include_private: true,
            include_generated: false,
            worker: None,
            settings: ProbeSettings {
                policy: ProbePolicy::Actionable,
                budget: 10,
                per_declaration_cap: 10,
                chunk_size: 16,
                max_heartbeats: None,
            },
        };

        let plan = plan_probes(&input, TEST_CONTEXT, &mut diagnostics);

        assert_eq!(plan.planned.len(), 6);
        assert_eq!(diagnostics.planned_exact_theorem, 3);
        assert_eq!(diagnostics.planned_reducible_definition, 3);
        assert_eq!(diagnostics.skipped_by_budget, 7);
        assert_eq!(
            diagnostics
                .status_by_match_class
                .get("reducible-definition")
                .map(|item| (item.planned, item.skipped_by_budget)),
            Some((3, 7))
        );
    }

    #[test]
    fn planned_private_pair_requests_private_probe_filter() {
        let anchor = declaration("workspace:Tiny:Tiny.local", "workspace", "Tiny.local");
        let mut private = declaration(
            "mathlib:Mathlib:_private.Mathlib.0.hidden",
            "mathlib",
            "_private.Mathlib.0.hidden",
        );
        private.visibility = "private".to_owned();
        let candidate = candidate(private, "statement-fingerprint", 100.0);
        let candidate_sets = vec![CandidateSet {
            anchor,
            candidates: vec![candidate],
        }];
        let policy = proof_grade_mathlib_policy();
        let review = rank_candidates(RankingInput {
            candidate_sets: &candidate_sets,
            semantic_evidence: &std::collections::BTreeMap::new(),
            source_facts: &SourceFacts::empty(),
            profile: RankingProfile::default(),
            comparison_policy: &policy,
        });
        let mut diagnostics = super::ProbeDiagnostics::default();
        let index = empty_index();
        let input = SemanticVerificationInput {
            candidate_sets: &candidate_sets,
            cheap_review: &review,
            local_index: VerificationIndex::new(&index),
            workspace: &workspace(),
            comparison_policy: &policy,
            enabled: true,
            include_private: false,
            include_generated: false,
            worker: None,
            settings: ProbeSettings {
                policy: ProbePolicy::Actionable,
                budget: 10,
                per_declaration_cap: 2,
                chunk_size: 16,
                max_heartbeats: None,
            },
        };

        let plan = plan_probes(&input, TEST_CONTEXT, &mut diagnostics);

        assert_eq!(plan.planned.len(), 1);
        assert!(plan.planned[0].include_private);
    }

    #[test]
    fn unsupported_pairs_are_classified_before_worker_calls() {
        let mut anchor = declaration("workspace:Tiny:Tiny.local", "workspace", "Tiny.local");
        anchor.kind = "inductive".to_owned();
        let candidate = candidate(
            declaration("mathlib:Mathlib:Mathlib.exact", "mathlib", "Mathlib.exact"),
            "statement-fingerprint",
            100.0,
        );
        let candidate_sets = vec![CandidateSet {
            anchor,
            candidates: vec![candidate],
        }];
        let policy = proof_grade_mathlib_policy();
        let review = rank_candidates(RankingInput {
            candidate_sets: &candidate_sets,
            semantic_evidence: &std::collections::BTreeMap::new(),
            source_facts: &SourceFacts::empty(),
            profile: RankingProfile::default(),
            comparison_policy: &policy,
        });
        let mut diagnostics = super::ProbeDiagnostics::default();
        let index = empty_index();
        let input = SemanticVerificationInput {
            candidate_sets: &candidate_sets,
            cheap_review: &review,
            local_index: VerificationIndex::new(&index),
            workspace: &workspace(),
            comparison_policy: &policy,
            enabled: true,
            include_private: true,
            include_generated: false,
            worker: None,
            settings: ProbeSettings {
                policy: ProbePolicy::Broad,
                budget: 10,
                per_declaration_cap: 2,
                chunk_size: 16,
                max_heartbeats: None,
            },
        };

        let plan = plan_probes(&input, TEST_CONTEXT, &mut diagnostics);

        assert!(plan.planned.is_empty());
        assert_eq!(plan.preflight_evidence.len(), 1);
        assert_eq!(diagnostics.unavailable_unsupported, 1);
        assert_eq!(diagnostics.unavailable_by_reason.get("unsupported"), Some(&1));
        let local_duplicate = diagnostics
            .obligation_yield
            .iter()
            .find(|item| item.kind == crate::SearchSemanticObligationKind::LocalDuplicate)
            .expect("unsupported preflight records stable obligation yield");
        assert_eq!(local_duplicate.planned, 1);
        assert_eq!(local_duplicate.unavailable, 1);
    }

    #[test]
    fn obligation_yield_records_verified_rejected_and_cached_results() {
        let planned = super::PlannedProbe {
            pair: lean_dup_worker::ProbePair {
                pair_id: "pair".to_owned(),
                left_declaration_id: "left".to_owned(),
                right_declaration_id: "right".to_owned(),
            },
            cache_key: "cache".to_owned(),
            obligation: super::ProbeObligation::ExactTheorem,
            facts: probe_facts(),
            right_module: "Tiny".to_owned(),
            right_origin: "workspace".to_owned(),
            left_module: "Tiny".to_owned(),
            left_origin: "workspace".to_owned(),
            include_private: false,
            include_generated: false,
        };
        let mut diagnostics = super::ProbeDiagnostics::default();

        super::record_planned_obligation(planned.obligation, &mut diagnostics);
        super::increment_yield(
            &mut diagnostics.obligation_yield,
            planned.obligation.semantic_kind(),
            crate::SearchSemanticObligationStatus::Cached,
        );
        super::record_evidence_diagnostic(
            &super::SemanticEvidence {
                pair_id: "pair".to_owned(),
                kind: super::EvidenceKind::ExactTheorem,
                status: super::EvidenceStatus::Verified,
                obligation: crate::SearchSemanticObligationKind::ExactTheorem,
                unavailable_reason: None,
                summary: None,
            },
            &planned,
            &mut diagnostics,
        );
        super::record_evidence_diagnostic(
            &super::SemanticEvidence {
                pair_id: "pair".to_owned(),
                kind: super::EvidenceKind::ExactTheorem,
                status: super::EvidenceStatus::Rejected,
                obligation: crate::SearchSemanticObligationKind::ExactTheorem,
                unavailable_reason: None,
                summary: None,
            },
            &planned,
            &mut diagnostics,
        );

        let exact = diagnostics
            .obligation_yield
            .iter()
            .find(|item| item.kind == crate::SearchSemanticObligationKind::ExactTheorem)
            .expect("exact theorem yield exists");
        assert_eq!(exact.planned, 1);
        assert_eq!(exact.cached, 1);
        assert_eq!(exact.verified, 1);
        assert_eq!(exact.rejected, 1);
        assert_eq!(diagnostics.verified_results, 1);
        assert_eq!(diagnostics.rejected_results, 1);
        super::record_probe_status(&mut diagnostics, &planned.facts, super::ProbeStatus::Cached);
        let source = diagnostics
            .status_by_source
            .get("symbolic-retrieval")
            .expect("source status exists");
        assert_eq!(source.cached, 1);
        assert_eq!(source.verified, 1);
        assert_eq!(source.rejected, 1);
    }

    fn empty_index() -> lean_dup_index::OpenedIndex {
        lean_dup_index::OpenedIndex::from_fixture_path(std::path::PathBuf::from("/tmp/nonexistent/index.sqlite"))
    }

    fn proof_grade_mathlib_policy() -> ComparisonEvidencePolicy {
        ComparisonEvidencePolicy::for_origin("mathlib", ComparisonEvidenceMode::ProofGrade)
    }

    fn workspace() -> ResolvedWorkspace {
        ResolvedWorkspace {
            requested_root: std::path::PathBuf::from("/tmp/project"),
            root: std::path::PathBuf::from("/tmp/project"),
            lakefile: std::path::PathBuf::from("/tmp/project/lakefile.toml"),
            module_roots: vec!["Tiny".to_owned()],
            selected_roots: vec!["Tiny".to_owned()],
            source_files: Vec::new(),
        }
    }

    fn probe_facts() -> super::ProbePlanningFacts {
        super::ProbePlanningFacts {
            source_id: "symbolic-retrieval".to_owned(),
            source_family: "symbolic".to_owned(),
            match_class: "exact-theorem".to_owned(),
            declaration_kind: "theorem+theorem".to_owned(),
            risk: super::ProbeRisk::Ordinary,
        }
    }

    fn candidate(declaration: HydratedDeclaration, contribution_kind: &str, score: f64) -> RetrievedCandidate {
        RetrievedCandidate {
            pair_id: format!("workspace:Tiny:Tiny.local::{}", declaration.declaration_id),
            declaration,
            score,
            explanation: CandidateExplanation {
                contributions: vec![KeyContribution {
                    kind: contribution_kind.to_owned(),
                    role: Some("conclusion_head".to_owned()),
                    display: Some("Eq".to_owned()),
                    key: contribution_kind.to_owned(),
                    score,
                }],
            },
            source_evidence: Vec::new(),
        }
    }

    #[test]
    fn probe_cache_key_tracks_content_closure_and_obligation() {
        use super::{ProbeObligation, probe_cache_key};
        use crate::ProbePolicy;
        use lean_dup_worker::ProbePair;

        let left = declaration("workspace:Tiny:Tiny.a", "workspace", "Tiny.a");
        let right = declaration("workspace:Tiny:Tiny.b", "workspace", "Tiny.b");
        let pair = ProbePair {
            pair_id: "p".to_owned(),
            left_declaration_id: left.declaration_id.clone(),
            right_declaration_id: right.declaration_id.clone(),
        };
        let key = |context| {
            probe_cache_key(
                &pair,
                &left,
                &right,
                ProbePolicy::Broad,
                ProbeObligation::ExactTheorem,
                context,
            )
        };
        let base = key(TEST_CONTEXT);
        assert_eq!(base, key(TEST_CONTEXT));
        assert_ne!(
            base,
            key(super::ProbeKeyContext {
                lean_version: "Lean 4.36.0",
                ..TEST_CONTEXT
            })
        );
        assert_ne!(
            base,
            key(super::ProbeKeyContext {
                probe_version: "probe.semantic.v2",
                ..TEST_CONTEXT
            })
        );
        // Obligation kinds scope the key.
        assert_ne!(
            base,
            probe_cache_key(
                &pair,
                &left,
                &right,
                ProbePolicy::Broad,
                ProbeObligation::ReducibleDefinition,
                TEST_CONTEXT
            )
        );
        // Statement content scopes the key.
        let mut edited = right.clone();
        edited.statement_text = "theorem edited".to_owned();
        assert_ne!(
            base,
            probe_cache_key(
                &pair,
                &left,
                &edited,
                ProbePolicy::Broad,
                ProbeObligation::ExactTheorem,
                TEST_CONTEXT
            )
        );
        // Definition body summaries scope the key.
        let mut edited = right.clone();
        edited.definition_body_summary = Some("body".to_owned());
        assert_ne!(
            base,
            probe_cache_key(
                &pair,
                &left,
                &edited,
                ProbePolicy::Broad,
                ProbeObligation::ExactTheorem,
                TEST_CONTEXT
            )
        );
    }

    #[test]
    fn probe_cache_key_closure_digest_resolves_edits() {
        use super::{ModuleClosureResolver, ProbeObligation, probe_cache_key};
        use crate::ProbePolicy;
        use lean_dup_worker::ProbePair;

        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path();
        let write = |module: &str, imports: &[&str], source: &str| {
            let relative = module.replace('.', "/");
            let ilean = root.join(".lake/build/lib/lean").join(relative.clone() + ".ilean");
            std::fs::create_dir_all(ilean.parent().unwrap()).unwrap();
            let entries: Vec<String> = imports
                .iter()
                .map(|name| format!("[\"{name}\",false,false,false]"))
                .collect();
            std::fs::write(
                ilean,
                format!(
                    "{{\"decls\":{{}},\"directImports\":[{}],\"module\":\"{module}\",\"version\":5}}",
                    entries.join(",")
                ),
            )
            .unwrap();
            let source_path = root.join(relative + ".lean");
            std::fs::create_dir_all(source_path.parent().unwrap()).unwrap();
            std::fs::write(source_path, source).unwrap();
        };
        write("Tiny", &["Dep"], "def tiny := 1");
        write("Dep", &[], "def dep := 1");
        write("Other", &[], "def other := 1");

        let left = declaration("workspace:Tiny:Tiny.a", "workspace", "Tiny.a");
        let right = declaration("workspace:Tiny:Tiny.b", "workspace", "Tiny.b");
        let pair = ProbePair {
            pair_id: "p".to_owned(),
            left_declaration_id: left.declaration_id.clone(),
            right_declaration_id: right.declaration_id.clone(),
        };
        let key = |root: &std::path::Path| {
            let resolver = ModuleClosureResolver::for_workspace(root);
            probe_cache_key(
                &pair,
                &left,
                &right,
                ProbePolicy::Broad,
                ProbeObligation::ExactTheorem,
                super::ProbeKeyContext {
                    closure_resolver: Some(&resolver),
                    ..TEST_CONTEXT
                },
            )
        };
        let before = key(root);
        // Editing a module outside the pair's closure leaves the key unchanged.
        write("Other", &[], "def other := 2");
        assert_eq!(before, key(root));
        // Editing a module inside the closure changes it (soundness guard).
        write("Dep", &[], "def dep := 2");
        assert_ne!(before, key(root));
    }

    fn declaration(id: &str, origin: &str, name: &str) -> HydratedDeclaration {
        HydratedDeclaration {
            handle: DeclarationHandle::from_fixture_id(id),
            declaration_id: id.to_owned(),
            origin: origin.to_owned(),
            module: name.rsplit_once('.').map(|(module, _)| module).unwrap_or("").to_owned(),
            qualified_name: name.to_owned(),
            display_name: name.rsplit('.').next().unwrap().to_owned(),
            kind: "theorem".to_owned(),
            visibility: "public".to_owned(),
            modifiers: Vec::new(),
            source_span: None,
            statement_text: "theorem".to_owned(),
            docstring_text: None,
            definition_body_summary: None,
            status_flags: Vec::new(),
            feature_version: "features.roles.v1".to_owned(),
            fingerprints: Fingerprints {
                statement: "statement".to_owned(),
                safe_binder_permutation: "permutation".to_owned(),
                connective_shape: "connective".to_owned(),
                conclusion_shape: "conclusion".to_owned(),
            },
            role_features: Vec::new(),
            binder_count: 0,
            low_signal_markers: Vec::new(),
        }
    }
}
