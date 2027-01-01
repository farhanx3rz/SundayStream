use std::hint::black_box;
use std::time::{Duration, Instant};

pub const MIN_TOKEN_LEN: usize = 16;
const MAX_AUTH_FAILURES: usize = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
const LOCKOUT_DURATION: Duration = Duration::from_secs(30);

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        diff |= (av ^ bv) as usize;
    }
    black_box(diff) == 0
}

pub struct AuthGate {
    auth_required: bool,
    expected_token: Option<String>,
    failures: Vec<Instant>,
    locked_until: Option<Instant>,
}

impl AuthGate {
    pub fn from_env() -> Self {
        let token = std::env::var("SUNDAY_STREAM_AUTH_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() >= MIN_TOKEN_LEN);

        if let Some(tok) = token {
            return Self {
                auth_required: true,
                expected_token: Some(tok),
                failures: Vec::new(),
                locked_until: None,
            };
        }

        let allow_unauth = std::env::var("SUNDAY_STREAM_ALLOW_UNAUTHENTICATED")
            .ok()
            .map(|s| {
                let low = s.trim().to_ascii_lowercase();
                low == "1" || low == "true"
            })
            .unwrap_or(false);

        if allow_unauth {
            eprintln!(
                "[sunday_stream][auth] WARNING: running without authentication (SUNDAY_STREAM_ALLOW_UNAUTHENTICATED enabled)"
            );
            return Self {
                auth_required: false,
                expected_token: None,
                failures: Vec::new(),
                locked_until: None,
            };
        }

        eprintln!(
            "[sunday_stream][auth] SUNDAY_STREAM_AUTH_TOKEN missing or < {MIN_TOKEN_LEN} chars; privileged commands disabled (fail-closed)"
        );
        Self {
            auth_required: true,
            expected_token: None,
            failures: Vec::new(),
            locked_until: None,
        }
    }

    #[cfg(test)]
    pub fn with_token(token: Option<&str>, allow_unauthenticated: bool) -> Self {
        if let Some(t) = token.map(str::trim).filter(|s| s.len() >= MIN_TOKEN_LEN) {
            return Self {
                auth_required: true,
                expected_token: Some(t.to_string()),
                failures: Vec::new(),
                locked_until: None,
            };
        }
        Self {
            auth_required: !allow_unauthenticated,
            expected_token: None,
            failures: Vec::new(),
            locked_until: None,
        }
    }

    pub fn auth_required(&self) -> bool {
        self.auth_required
    }

    pub fn is_valid_readonly(&self, provided: Option<&str>) -> bool {
        if !self.auth_required {
            return true;
        }
        if let Some(until) = self.locked_until {
            if Instant::now() < until {
                return false;
            }
        }
        let Some(expected) = self.expected_token.as_deref() else {
            return false;
        };
        let Some(cand) = provided else {
            return false;
        };
        ct_eq(expected.as_bytes(), cand.as_bytes())
    }

    pub fn verify(&mut self, provided: Option<&str>) -> Result<(), (u16, &'static str)> {
        self.verify_at(provided, Instant::now())
    }

    fn verify_at(
        &mut self,
        provided: Option<&str>,
        now: Instant,
    ) -> Result<(), (u16, &'static str)> {
        if !self.auth_required {
            return Ok(());
        }
        if let Some(until) = self.locked_until {
            if now < until {
                return Err((429, "Too many failed authentication attempts"));
            }
            self.locked_until = None;
            self.failures.clear();
        }
        let Some(expected) = self.expected_token.as_deref() else {
            return Err((401, "Host authentication token not configured"));
        };
        if let Some(cand) = provided {
            if ct_eq(expected.as_bytes(), cand.as_bytes()) {
                self.failures.clear();
                self.locked_until = None;
                return Ok(());
            }
        }
        self.failures
            .retain(|&ts| now.saturating_duration_since(ts) <= FAILURE_WINDOW);
        self.failures.push(now);
        if self.failures.len() >= MAX_AUTH_FAILURES {
            self.locked_until = Some(now + LOCKOUT_DURATION);
            return Err((429, "Too many failed authentication attempts"));
        }
        Err((401, "Authentication required"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_matches_and_rejects() {
        assert!(ct_eq(b"secret-token-1234", b"secret-token-1234"));
        assert!(!ct_eq(b"secret-token-1234", b"secret-token-1235"));
        assert!(!ct_eq(b"secret-token-1234", b"secret-token-123"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn fail_closed_when_token_missing_or_short() {
        let mut g1 = AuthGate::with_token(None, false);
        assert!(g1.auth_required());
        assert_eq!(
            g1.verify(None),
            Err((401, "Host authentication token not configured"))
        );
        assert!(!g1.is_valid_readonly(Some("anything")));

        let mut g2 = AuthGate::with_token(Some("too-short"), false);
        assert!(g2.auth_required());
        assert_eq!(
            g2.verify(Some("too-short")),
            Err((401, "Host authentication token not configured"))
        );
    }

    #[test]
    fn valid_token_succeeds_and_invalid_triggers_lockout_and_recovery() {
        let tok = "valid-stream-token-0123456789";
        let mut gate = AuthGate::with_token(Some(tok), false);
        let t0 = Instant::now();

        assert_eq!(gate.verify_at(Some(tok), t0), Ok(()));
        assert!(gate.is_valid_readonly(Some(tok)));
        assert!(!gate.is_valid_readonly(Some("wrong-token")));

        for i in 0..4 {
            assert_eq!(
                gate.verify_at(Some("wrong-token"), t0 + Duration::from_secs(i + 1)),
                Err((401, "Authentication required"))
            );
        }
        // 5th failure triggers 30s lockout
        assert_eq!(
            gate.verify_at(Some("wrong-token"), t0 + Duration::from_secs(5)),
            Err((429, "Too many failed authentication attempts"))
        );
        // Even the valid token is blocked during lockout
        assert_eq!(
            gate.verify_at(Some(tok), t0 + Duration::from_secs(10)),
            Err((429, "Too many failed authentication attempts"))
        );
        // Recovers after lockout expires
        assert_eq!(
            gate.verify_at(Some(tok), t0 + Duration::from_secs(36)),
            Ok(())
        );
    }

    #[test]
    fn explicit_unauthenticated_opt_in_disables_gate() {
        let mut gate = AuthGate::with_token(None, true);
        assert!(!gate.auth_required());
        assert_eq!(gate.verify(None), Ok(()));
        assert!(gate.is_valid_readonly(None));
    }
}
