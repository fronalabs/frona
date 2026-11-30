//! Application ranking and validation for one in-memory adjudication dialogue.
use super::*;
use frona_harness::turn::Decision as InspectionDecision;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Keep the evaluated plan and original source together even when execution stops.
#[derive(Debug)]
pub(super) struct AdjudicationCandidate {
    pub plan: AssemblePlan,
    pub submission: AdjudicationResult,
}

pub(super) struct AdjudicationInspection {
    consolidator: GateContext,
    ontology: Ontology,
    candidates: Vec<Proposal>,
    projected_abox: Vec<Triple>,
    accepted_edits: Vec<SchemaEdit>,
    most_edits: AtomicUsize,
}

impl AdjudicationInspection {
    pub fn new(
        consolidator: GateContext,
        ontology: Ontology,
        candidates: Vec<Proposal>,
        projected_abox: Vec<Triple>,
        accepted_edits: Vec<SchemaEdit>,
    ) -> Self {
        Self {
            consolidator,
            ontology,
            candidates,
            projected_abox,
            accepted_edits,
            most_edits: AtomicUsize::new(0),
        }
    }

    pub async fn inspect(
        &self,
        submission: AdjudicationResult,
    ) -> Result<InspectionDecision<AdjudicationCandidate>, Error> {
        let consolidator = &self.consolidator;
        let bad: Vec<_> = submission
            .decisions
            .iter()
            .flat_map(|decision| decision.decision.proposed_terms())
            .filter_map(|term| consolidator.prefixes.validate_term(term.as_ref()).err())
            .map(|error| format!("- {error}"))
            .collect();
        if !bad.is_empty() {
            return Ok(InspectionDecision::revise(
                consolidator.prompts.bad_term(&bad.join("\n"))?,
            ));
        }
        let (plan, rejected) = consolidator
            .gate_submission(
                &self.ontology,
                &self.candidates,
                &submission,
                &self.projected_abox,
                &self.accepted_edits,
            )
            .await?;
        let improved = plan.edits.len() >= self.most_edits.load(Ordering::Relaxed);
        if improved {
            self.most_edits.store(plan.edits.len(), Ordering::Relaxed);
        }
        let candidate = AdjudicationCandidate { plan, submission };
        if rejected.is_empty() {
            return Ok(if improved {
                InspectionDecision::accept(candidate)
            } else {
                InspectionDecision::abandon("complete revision is worse than retained adjudication")
            });
        }
        let feedback = consolidator
            .prompts
            .reject(&[("rejections", &rejected.join("\n"))])?;
        let decision = InspectionDecision::revise(feedback);
        Ok(if improved {
            decision.retain(candidate)
        } else {
            decision
        })
    }
}
