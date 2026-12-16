use super::SourceAudit;
use crate::ContextEvaluationAudit;
use plakous_model::{Digest, DigestDomain};

fn choose(
    before: u64,
    probes: &[(u64, bool)],
) -> Result<(Option<usize>, usize), Box<dyn std::error::Error>> {
    let digest = Digest::sha256(DigestDomain::ContextAdmission, 1, &[b"boundary"])?;
    let measurement = Digest::sha256(DigestDomain::TokenMeasurement, 1, &[b"boundary"])?;
    let source = SourceAudit::Fresh {
        audit: ContextEvaluationAudit::new(measurement, digest, before)?,
        occupancy: Some(before),
    };
    let mut best = None;
    for (depth, &(after, clears)) in (1..).zip(probes) {
        if source.prefers(after, clears, true, best.map(|(_, tokens)| tokens)) {
            if clears {
                return Ok((Some(depth), depth));
            }
            best = Some((depth, after));
        }
    }
    Ok((best.map(|(depth, _)| depth), probes.len()))
}

#[test]
fn near_null_placeholder_is_not_an_eligible_fold() -> Result<(), Box<dyn std::error::Error>> {
    for before in [1000, 1001] {
        for clears in [false, true] {
            assert_eq!(choose(before, &[(951, clears)])?, (None, 1));
            assert_eq!(choose(before, &[(950, clears)])?, (Some(1), 1));
        }
    }
    Ok(())
}

#[test]
fn fresh_source_audit_enforces_the_minimum_even_below_the_landing_fence()
-> Result<(), Box<dyn std::error::Error>> {
    let digest = Digest::sha256(DigestDomain::ContextAdmission, 1, &[b"boundary"])?;
    let measurement = Digest::sha256(DigestDomain::TokenMeasurement, 1, &[b"boundary"])?;
    let source = SourceAudit::Fresh {
        audit: ContextEvaluationAudit::new(measurement, digest, 1_000)?,
        occupancy: Some(1_000),
    };
    assert_eq!(
        source.no_eligible_detail(false),
        "no consumed tool-result candidates or replay-omission successor"
    );
    assert_eq!(
        source.no_eligible_detail(true),
        "no offline successor meets the 5% reduction minimum and fits"
    );
    let rescue = SourceAudit::UnboundRescue {
        audit: ContextEvaluationAudit::new(measurement, digest, 1_000)?,
        occupancy: Some(1_000),
    };
    for has_candidates in [false, true] {
        assert_eq!(
            rescue.no_eligible_detail(has_candidates),
            "no unbound-replay rescue successor prepares below the landing fence"
        );
    }
    for clears in [true, false] {
        for wire in [true, false] {
            assert_eq!(rescue.prefers(951, clears, wire, None), clears && wire);
            assert!(!source.prefers(951, clears, wire, None));
            assert!(source.prefers(950, clears, wire, None));
        }
    }
    Ok(())
}

#[test]
fn anchored_fence_does_not_make_expansion_useful_and_depths_are_non_monotone()
-> Result<(), Box<dyn std::error::Error>> {
    for (probes, expected) in [
        (&[(104, false), (90, true), (96, false)][..], (Some(2), 2)),
        (&[(104, true), (101, true)], (None, 2)),
        (&[(90, false), (80, false), (85, false)], (Some(2), 3)),
        (&[(80, false), (90, true), (70, true)], (Some(2), 2)),
    ] {
        assert_eq!(choose(100, probes)?, expected, "{probes:?}");
    }
    Ok(())
}
