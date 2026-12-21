//! Built-in presets: named matchers, per-tool settings and Affinity rules for a
//! known kind of Backend. Config entries with the same name replace preset
//! entries; `disable` removes them (see [`crate::effective`]).

use std::time::Duration;

use crate::config::{
    AffinityRule, Carry, MatchCondition, MatchOutcome, Matcher, Mint, Preset, ToolSettings,
};

const MIN: u64 = 60;

pub(crate) fn matchers(preset: Preset) -> Vec<Matcher> {
    match preset {
        Preset::Firecrawl => firecrawl::matchers(),
    }
}

/// Per-tool settings keyed by tool name (the tool name is the entry name).
pub(crate) fn tools(preset: Preset) -> Vec<(String, ToolSettings)> {
    match preset {
        Preset::Firecrawl => firecrawl::tools(),
    }
}

pub(crate) fn affinity(preset: Preset) -> Vec<AffinityRule> {
    match preset {
        Preset::Firecrawl => firecrawl::affinity(),
    }
}

/// Hosted Firecrawl MCP (`/v2/mcp`), keyless and keyed alike. Messages are
/// matched as published by the open-source server; they are prose, not a
/// contract, so each is a named entry users can override.
mod firecrawl {
    use super::{
        AffinityRule, Carry, Duration, MIN, MatchCondition, MatchOutcome, Matcher, Mint,
        ToolSettings,
    };

    fn m(
        name: &str,
        when: MatchCondition,
        outcome: MatchOutcome,
        guess_min: Option<u64>,
    ) -> Matcher {
        Matcher {
            name: name.to_owned(),
            when,
            outcome,
            cooldown_guess: guess_min.map(|g| Duration::from_secs(g * MIN)),
        }
    }

    pub(super) fn matchers() -> Vec<Matcher> {
        use MatchCondition::{ErrorCode, HttpStatus, IsErrorContains, IsErrorPrefix};
        use MatchOutcome::{Exhausted, NotDelivered, RefusedTransient};
        vec![
            m(
                "firecrawl-keyless-daily-limit",
                IsErrorPrefix("Firecrawl's daily limit without an account was reached.".into()),
                Exhausted,
                Some(60),
            ),
            m(
                "firecrawl-keyless-limited",
                IsErrorPrefix("Firecrawl limited this request made without an account.".into()),
                RefusedTransient,
                None,
            ),
            m(
                "firecrawl-keyless-unavailable",
                IsErrorPrefix("Anonymous keyless access is unavailable for this request.".into()),
                RefusedTransient,
                None,
            ),
            m(
                "firecrawl-keyless-eligibility-down",
                IsErrorPrefix(
                    "The anonymous keyless eligibility check is temporarily unavailable.".into(),
                ),
                NotDelivered,
                None,
            ),
            m(
                "firecrawl-needs-account",
                IsErrorPrefix("This tool needs a Firecrawl account.".into()),
                RefusedTransient,
                None,
            ),
            m(
                "firecrawl-insufficient-credits",
                ErrorCode("insufficient_credits".into()),
                Exhausted,
                Some(15),
            ),
            m(
                "firecrawl-insufficient-credits-text",
                IsErrorContains("Insufficient credits to perform this request.".into()),
                Exhausted,
                Some(15),
            ),
            m("firecrawl-http-402", HttpStatus(402), Exhausted, Some(15)),
            m(
                "firecrawl-rate-limited",
                ErrorCode("rate_limited".into()),
                NotDelivered,
                None,
            ),
        ]
    }

    fn tool(retry_safe: bool, deadline_min: Option<u64>) -> ToolSettings {
        ToolSettings {
            retry_safe: Some(retry_safe),
            idle: None,
            deadline: deadline_min.map(|d| Duration::from_secs(d * MIN)),
        }
    }

    pub(super) fn tools() -> Vec<(String, ToolSettings)> {
        [
            ("firecrawl_scrape", tool(true, None)),
            ("firecrawl_search", tool(true, None)),
            ("firecrawl_map", tool(true, None)),
            ("firecrawl_parse", tool(true, None)),
            // Can block with no cap.
            ("firecrawl_crawl", tool(false, Some(30))),
            ("firecrawl_agent", tool(false, None)),
            // Runs up to 300 s.
            ("firecrawl_interact", tool(false, Some(6))),
        ]
        .into_iter()
        .map(|(name, t)| (name.to_owned(), t))
        .collect()
    }

    pub(super) fn affinity() -> Vec<AffinityRule> {
        vec![AffinityRule {
            name: "firecrawl-upload".into(),
            mint: Mint {
                tool: "firecrawl_parse".into(),
                result: Some("/structuredContent/uploadRef".into()),
                result_regex: Some(r#""uploadRef"\s*:\s*"([^"]+)""#.into()),
                expires_at: Some("/structuredContent/expiresAt".into()),
            },
            carry: vec![Carry {
                tool: "firecrawl_parse".into(),
                argument: "/uploadRef".into(),
            }],
        }]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn firecrawl_entry_names_are_unique() {
        let names: Vec<_> = matchers(Preset::Firecrawl)
            .into_iter()
            .map(|m| m.name)
            .collect();
        let unique: HashSet<_> = names.iter().collect();
        assert_eq!(names.len(), unique.len());
    }

    #[test]
    fn firecrawl_affinity_regex_compiles_and_extracts() {
        let rule = &affinity(Preset::Firecrawl)[0];
        let re = regex::Regex::new(rule.mint.result_regex.as_deref().unwrap()).unwrap();
        let caps = re.captures(r#"{"uploadRef": "up_123", "x": 1}"#).unwrap();
        assert_eq!(&caps[1], "up_123");
    }

    #[test]
    fn firecrawl_billed_job_tools_are_not_retry_safe() {
        let tools = tools(Preset::Firecrawl);
        let safe = |n: &str| tools.iter().find(|(t, _)| t == n).unwrap().1.retry_safe;
        assert_eq!(safe("firecrawl_scrape"), Some(true));
        assert_eq!(safe("firecrawl_agent"), Some(false));
    }
}
