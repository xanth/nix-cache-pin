//! Wall-clock build-time budget.
//!
//! A pin with `buildTimeBudget` may select a newer channel release whose
//! required packages are not all cached, provided Hydra's recorded build times
//! for the uncached ones sum to at most the budget. The search records exactly
//! which store paths it priced ([`BudgetAllowance`]); the final-graph gate
//! accepts those misses and nothing else.

use crate::narinfo::{Availability, PackageCheckResult, VerifyResult};
use std::{fmt, str::FromStr, time::Duration};

/// A wall-clock duration written `H:M:S` or `H:M:S.mmm`, for example
/// `0:0:0.300` or `0:5:0`. Minutes and seconds are below 60; the fraction has
/// at most three digits (milliseconds).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BuildTimeBudget(Duration);

impl BuildTimeBudget {
    #[must_use]
    pub fn duration(self) -> Duration {
        self.0
    }
}

impl FromStr for BuildTimeBudget {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || {
            format!("invalid build time budget {text:?}: expected H:M:S or H:M:S.mmm, e.g. 0:5:0")
        };
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        let mut parts = text.split(':');
        let (Some(hours), Some(minutes), Some(seconds), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(invalid());
        };
        let (whole, millis) = match seconds.split_once('.') {
            Some((whole, fraction)) if digits(fraction) && fraction.len() <= 3 => {
                let scaled = format!("{fraction:0<3}");
                (whole, scaled.parse::<u64>().map_err(|_| invalid())?)
            }
            Some(_) => return Err(invalid()),
            None => (seconds, 0),
        };
        if ![hours, minutes, whole].into_iter().all(digits) {
            return Err(invalid());
        }
        let hours: u64 = hours.parse().map_err(|_| invalid())?;
        let minutes: u64 = minutes.parse().map_err(|_| invalid())?;
        let whole: u64 = whole.parse().map_err(|_| invalid())?;
        if minutes >= 60 || whole >= 60 {
            return Err(invalid());
        }
        let seconds = hours
            .checked_mul(3600)
            .and_then(|total| total.checked_add(minutes * 60 + whole))
            .ok_or_else(invalid)?;
        Ok(Self(
            Duration::from_secs(seconds) + Duration::from_millis(millis),
        ))
    }
}

impl fmt::Display for BuildTimeBudget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_duration(f, self.0)
    }
}

/// `H:MM:SS.mmm`, the canonical spelling of a budget or a build time.
#[must_use]
pub fn format_duration(duration: Duration) -> String {
    BuildTimeBudget(duration).to_string()
}

fn write_duration(f: &mut fmt::Formatter<'_>, duration: Duration) -> fmt::Result {
    let millis = duration.as_millis();
    let seconds = millis / 1000;
    write!(
        f,
        "{}:{:02}:{:02}.{:03}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        millis % 1000
    )
}

impl serde::Serialize for BuildTimeBudget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for BuildTimeBudget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Which Hydra build a package's local build time was taken from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PriceBasis {
    /// The successful build at the release's own evaluation.
    EvalBuild,
    /// The release's build failed; the job's most recent successful build.
    LastSuccess,
}

/// One uncached required package and the Hydra build that prices it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetedBuild {
    pub package: String,
    pub store_path: String,
    pub hydra_build: i64,
    #[serde(
        serialize_with = "serialize_duration",
        deserialize_with = "deserialize_duration"
    )]
    pub wall_time: Duration,
    pub basis: PriceBasis,
}

/// The uncached packages a search accepted at `rev` under `budget`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetAllowance {
    pub rev: String,
    pub budget: BuildTimeBudget,
    pub builds: Vec<BudgetedBuild>,
}

impl BudgetAllowance {
    #[must_use]
    pub fn total(&self) -> Duration {
        self.builds.iter().map(|build| build.wall_time).sum()
    }

    #[must_use]
    pub fn within_budget(&self) -> bool {
        self.total() <= self.budget.duration()
    }

    /// The priced build for an unaccepted result, if this allowance covers it:
    /// the same package at the same store path, missing for no other reason.
    #[must_use]
    pub fn priced(&self, result: &PackageCheckResult) -> Option<&BudgetedBuild> {
        if !is_plain_miss(result) {
            return None;
        }
        let store_path = result.store_path.as_deref()?;
        self.builds
            .iter()
            .find(|build| build.package == result.package && build.store_path == store_path)
    }

    /// Whether `check` is acceptable with this allowance: every required
    /// result is cached or priced here, the total fits, no wish is cached,
    /// and it is the revision the allowance was granted for.
    #[must_use]
    pub fn covers(&self, check: &VerifyResult) -> bool {
        check.rev == self.rev
            && self.within_budget()
            && !check.results.is_empty()
            && !check.wish_results.iter().any(|wish| wish.cached)
            && check
                .results
                .iter()
                .all(|result| result.accepted() || self.priced(result).is_some())
    }
}

/// A required result that is uncached only because its narinfo is absent.
/// Unknown availability, evaluation or closure errors and version-gate
/// rejections are never priced.
#[must_use]
pub fn is_plain_miss(result: &PackageCheckResult) -> bool {
    !result.cached
        && result.availability == Availability::Missing
        && result.store_path.is_some()
        && result.error.is_none()
        && result.version_error.is_none()
        && result.version_rejected_by.is_empty()
}

fn deserialize_duration<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Duration, D::Error> {
    <BuildTimeBudget as serde::Deserialize>::deserialize(deserializer)
        .map(BuildTimeBudget::duration)
}

fn serialize_duration<S: serde::Serializer>(
    duration: &Duration,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&format_duration(*duration))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(text: &str) -> BuildTimeBudget {
        text.parse().unwrap()
    }

    #[test]
    fn parses_hours_minutes_seconds_and_milliseconds() {
        assert_eq!(budget("0:0:0.300").duration(), Duration::from_millis(300));
        assert_eq!(budget("0:5:0").duration(), Duration::from_secs(300));
        assert_eq!(
            budget("1:02:03.4").duration(),
            Duration::from_millis(3_723_400)
        );
        assert_eq!(budget("0:0:0.05").duration(), Duration::from_millis(50));
        assert_eq!(budget("36:0:0").duration(), Duration::from_secs(36 * 3600));
        assert_eq!(budget("0:0:0").duration(), Duration::ZERO);
    }

    #[test]
    fn rejects_malformed_budgets() {
        for text in [
            "",
            "5",
            "0:5",
            "0:0:0:0",
            "0:60:0",
            "0:0:60",
            "0:0:0.",
            "0:0:0.1234",
            "-1:0:0",
            "0:-1:0",
            "a:b:c",
            "0:0:1e3",
            " 0:5:0",
            "0:5:0 ",
            "0::0",
            "0:0:.5",
            "99999999999999999999:0:0",
        ] {
            assert!(
                text.parse::<BuildTimeBudget>().is_err(),
                "{text:?} was accepted"
            );
        }
    }

    #[test]
    fn displays_canonically_and_round_trips_through_serde() {
        assert_eq!(budget("0:5:0").to_string(), "0:05:00.000");
        assert_eq!(budget("1:2:3.4").to_string(), "1:02:03.400");
        let json = serde_json::to_string(&budget("0:0:0.300")).unwrap();
        assert_eq!(json, "\"0:00:00.300\"");
        assert_eq!(
            serde_json::from_str::<BuildTimeBudget>(&json).unwrap(),
            budget("0:0:0.3")
        );
        assert!(serde_json::from_str::<BuildTimeBudget>("\"5m\"").is_err());
        assert!(serde_json::from_str::<BuildTimeBudget>("300").is_err());
    }

    fn result(package: &str, path: &str, availability: Availability) -> PackageCheckResult {
        PackageCheckResult {
            package: package.into(),
            target: None,
            cached: availability == Availability::Cached,
            availability,
            cache: None,
            store_path: Some(path.into()),
            error: None,
            version: None,
            version_error: None,
            version_rejected_by: Vec::new(),
            cache_attempts: Vec::new(),
        }
    }

    fn allowance(budget_text: &str, seconds: &[(&str, &str, u64)]) -> BudgetAllowance {
        BudgetAllowance {
            rev: "rev".into(),
            budget: budget(budget_text),
            builds: seconds
                .iter()
                .map(|(package, path, secs)| BudgetedBuild {
                    package: (*package).into(),
                    store_path: (*path).into(),
                    hydra_build: 1,
                    wall_time: Duration::from_secs(*secs),
                    basis: PriceBasis::EvalBuild,
                })
                .collect(),
        }
    }

    fn check(results: Vec<PackageCheckResult>) -> VerifyResult {
        VerifyResult {
            rev: "rev".into(),
            all_cached: false,
            results,
            wish_results: Vec::new(),
        }
    }

    #[test]
    fn covers_exactly_the_priced_misses_within_budget() {
        let allowed = allowance(
            "0:5:0",
            &[
                ("slow", "/nix/store/a-slow", 120),
                ("big", "/nix/store/b-big", 180),
            ],
        );
        assert_eq!(allowed.total(), Duration::from_secs(300));
        let ok = check(vec![
            result("hello", "/nix/store/h-hello", Availability::Cached),
            result("slow", "/nix/store/a-slow", Availability::Missing),
            result("big", "/nix/store/b-big", Availability::Missing),
        ]);
        assert!(allowed.covers(&ok));

        // A different output path is a different build: not priced.
        let moved = check(vec![result(
            "slow",
            "/nix/store/z-slow",
            Availability::Missing,
        )]);
        assert!(!allowed.covers(&moved));
        // An unpriced miss.
        let extra = check(vec![result(
            "other",
            "/nix/store/o-other",
            Availability::Missing,
        )]);
        assert!(!allowed.covers(&extra));
        // Unknown availability is never priced.
        let unknown = check(vec![result(
            "slow",
            "/nix/store/a-slow",
            Availability::Unknown,
        )]);
        assert!(!allowed.covers(&unknown));
        // A version-gate rejection is never priced.
        let mut gated = result("slow", "/nix/store/a-slow", Availability::Missing);
        gated.version_rejected_by.push("too old".into());
        assert!(!allowed.covers(&check(vec![gated])));
        // Another revision.
        let mut other_rev = ok.clone();
        other_rev.rev = "other".into();
        assert!(!allowed.covers(&other_rev));
        // A cached wish still requires promotion.
        let mut wished = ok.clone();
        wished
            .wish_results
            .push(result("wish", "/nix/store/w-wish", Availability::Cached));
        assert!(!allowed.covers(&wished));
        // No results proves nothing.
        assert!(!allowed.covers(&check(Vec::new())));
    }

    #[test]
    fn an_allowance_over_its_budget_covers_nothing() {
        let over = allowance("0:4:59.999", &[("slow", "/nix/store/a-slow", 300)]);
        assert!(!over.within_budget());
        assert!(!over.covers(&check(vec![result(
            "slow",
            "/nix/store/a-slow",
            Availability::Missing
        )])));
    }
}
