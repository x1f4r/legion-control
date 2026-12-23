//! Every test of this crate that uses only its public interface, in one program: a program per file
//! would compile and link the same generic code once for each of them. Only `perf_scale` stays on
//! its own, because CI also builds that one alone, optimised, to measure throughput.

mod safety_common;

mod adversary_and_symlinks;
mod conflict_resolutions;
mod crash_kill;
mod deletion_brake;
mod index_damage;
mod membership_and_rollback;
mod placement_races;
mod platform_rules;
mod race_stress;
mod real_disk;
mod review3_resilience;
mod review4_resilience;
mod review5_resilience;
mod review6_resilience;
mod review_probes;
mod simulator;
mod version_props;
