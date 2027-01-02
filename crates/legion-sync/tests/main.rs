//! Every test of this crate that uses only its public interface, in one program: a program per file
//! would compile and link the same generic code once for each of them.

mod safety_common;

mod adversary_and_symlinks;
mod bring_back;
mod conflict_resolutions;
mod crash_kill;
mod deletion_brake;
mod histories;
mod index_damage;
mod long_pull;
mod membership_and_rollback;
mod perf_scale;
mod placement_races;
mod platform_rules;
mod race_stress;
mod real_disk;
mod restored;
mod review3_resilience;
mod review4_resilience;
mod review5_resilience;
mod review6_resilience;
mod review_probes;
mod simulator;
mod version_props;
