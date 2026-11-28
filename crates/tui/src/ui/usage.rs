//! What a session has spent, in tokens: the sums of the usage the provider
//! reported for each model request. No prices: the harness has no price
//! table, so it shows the counts a bill is made from and nothing it would
//! have to invent.

use open_max_core::sessions::TokenUsage;

/// Token sums over the requests whose reply reported usage. A request whose
/// reply reported none adds nothing, and a provider that never reports
/// leaves `requests` at zero, which reads as "not reported", not as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub requests: u64,
    pub prompt: u64,
    pub completion: u64,
    /// Cached prompt tokens, over the requests that reported the field.
    pub cached: u64,
    /// How many requests reported cached tokens, and their prompt tokens.
    pub cached_requests: u64,
    pub cached_prompt: u64,
}

impl Totals {
    /// The session's usage record, the one source of these totals: the core
    /// appends a request's line before it sends that request's usage event,
    /// so summing the events on top of the record would count a request
    /// twice whenever its event arrives after the record was read.
    pub fn from_records(records: &[TokenUsage]) -> Self {
        let mut totals = Self::default();
        for record in records {
            totals.add(record.prompt_tokens, record.completion_tokens, record.cached_tokens);
        }
        totals
    }

    fn add(&mut self, prompt: u64, completion: u64, cached: Option<u64>) {
        self.requests += 1;
        self.prompt = self.prompt.saturating_add(prompt);
        self.completion = self.completion.saturating_add(completion);
        if let Some(cached) = cached {
            self.cached_requests += 1;
            self.cached = self.cached.saturating_add(cached);
            self.cached_prompt = self.cached_prompt.saturating_add(prompt);
        }
    }

    /// The exact rows `/status` and `/usage` show, as (label, value).
    pub fn rows(&self) -> [(&'static str, String); 3] {
        const NONE: &str = "not reported";
        if self.requests == 0 {
            return [("tokens in", NONE.into()), ("  cached", NONE.into()), ("tokens out", NONE.into())];
        }
        let cached = if self.cached_requests == 0 {
            NONE.to_string()
        } else {
            let share = self.cached as f64 / self.cached_prompt.max(1) as f64 * 100.0;
            let mut row = format!("{} ({share:.0}%)", exact(self.cached));
            if self.cached_requests < self.requests {
                row.push_str(&format!(", reported by {} of {} requests", self.cached_requests, self.requests));
            }
            row
        };
        let requests = match self.requests {
            1 => "1 request".to_string(),
            n => format!("{n} requests"),
        };
        [
            ("tokens in", format!("{} over {requests}", exact(self.prompt))),
            ("  cached", cached),
            ("tokens out", exact(self.completion)),
        ]
    }
}

/// What the totals leave out, when that can be known: the core writes the
/// record best effort (a full disk drops a line, and a session no longer
/// indexed takes none), so a sitting that received usage for more of the
/// session's requests than the record holds names the shortfall rather
/// than pass the record's sums off as complete.
pub fn shortfall(recorded: u64, received: u64) -> Option<String> {
    let missing = received.checked_sub(recorded).filter(|missing| *missing > 0)?;
    let requests = if missing == 1 { "request" } else { "requests" };
    Some(format!(
        "the session's usage record lacks at least {missing} {requests} whose usage arrived in this sitting, so these totals leave them out"
    ))
}

/// A token count with thousands separators: `1,234,567`.
pub fn exact(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rows say "not reported" until a reply reports usage, give the
    /// cached share only over the requests that reported it, and name how
    /// many those were when not all of them did.
    #[test]
    fn totals_report_only_what_the_provider_reported() {
        let mut totals = Totals::default();
        assert!(totals.rows().iter().all(|(_, value)| value == "not reported"));
        totals.add(12_000, 340, None);
        let rows = totals.rows();
        assert_eq!(rows[0].1, "12,000 over 1 request");
        assert_eq!(rows[1].1, "not reported");
        assert_eq!(rows[2].1, "340");
        totals.add(1_000_000, 1_660, Some(750_000));
        assert_eq!(totals.rows()[0].1, "1,012,000 over 2 requests");
        assert_eq!(totals.rows()[1].1, "750,000 (75%), reported by 1 of 2 requests");
        let records = [
            TokenUsage { prompt_tokens: 100, completion_tokens: 5, cached_tokens: Some(40), ..Default::default() },
            TokenUsage { prompt_tokens: 300, completion_tokens: 7, cached_tokens: Some(0), ..Default::default() },
        ];
        let restored = Totals::from_records(&records);
        assert_eq!(restored.rows()[1].1, "40 (10%)");
        assert_eq!(restored.rows()[2].1, "12");
        assert_eq!(exact(1_234_567), "1,234,567");
        assert_eq!(shortfall(3, 3), None);
        assert_eq!(shortfall(5, 2), None, "requests from before this sitting are in the record only");
        assert!(shortfall(1, 2).unwrap().contains("at least 1 request whose"));
        assert!(shortfall(0, 3).unwrap().contains("at least 3 requests whose"));
    }
}
