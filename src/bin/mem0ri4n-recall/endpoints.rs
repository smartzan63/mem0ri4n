//! Which servers a prompt recall asks, and how their answers are merged
//! (the endpoint contract): a personal endpoint, a team endpoint or both,
//! each in its own thread with its own wall deadline, 3 personal + 2 team
//! slots with spill-over, no ranking across servers. Settings:
//! docs/configuration.md.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use mem0ri4n::team_switch::team_off;

pub const PERSONAL_LABEL: &str = "personal";
pub const PERSONAL_SLOTS: usize = 3;
pub const TEAM_SLOTS: usize = 2;
pub const DEFAULT_DEADLINE_MS: u64 = 1500;
pub const DEFAULT_TEAM_DEADLINE_MS: u64 = 1500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Personal,
    Both,
    Team,
}

impl Mode {
    /// Unknown values read as personal: the safe side, no prompt text leaves
    /// for a team server the user did not clearly ask for.
    pub fn parse(v: Option<&str>) -> (Mode, Option<String>) {
        match v.map(str::trim) {
            None | Some("" | "personal") => (Mode::Personal, None),
            Some("both") => (Mode::Both, None),
            Some("team") => (Mode::Team, None),
            Some(other) => (
                Mode::Personal,
                Some(format!("MEM0RI4N_MODE={other:?} unknown, using personal")),
            ),
        }
    }

    pub fn personal(self) -> bool {
        self != Mode::Team
    }

    pub fn team(self) -> bool {
        self != Mode::Personal
    }
}

/// One server to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub label: String,
    pub url: String,
    pub key: String,
    pub team: bool,
    pub deadline: Duration,
    /// Scopes sent with every search (`MEM0RI4N_RECALL_SCOPES`, personal
    /// only); empty: the key's default reads.
    pub scopes: Vec<String>,
}

/// The settings read once from the environment.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub mode: Option<String>,
    /// `MEM0RI4N_URL`; unset: no personal endpoint, never a default URL.
    pub url: Option<String>,
    pub key: Option<String>,
    pub team_url: Option<String>,
    pub team_key: Option<String>,
    pub team_label: Option<String>,
    pub team_recall: Option<String>,
    pub deadline_ms: Option<String>,
    pub team_deadline_ms: Option<String>,
    pub recall_scopes: Option<String>,
}

fn ms(v: Option<&str>, default: u64) -> Duration {
    Duration::from_millis(
        v.and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(default),
    )
}

/// The endpoints to ask for one prompt, and one log note per endpoint left
/// out. Personal needs a key; team needs URL and key.
pub fn plan(s: &Settings, cwd: Option<&Path>) -> (Vec<Endpoint>, Vec<String>) {
    let (mode, mode_note) = Mode::parse(s.mode.as_deref());
    let mut notes: Vec<String> = mode_note.into_iter().collect();
    let mut eps = Vec::new();
    if mode.personal() {
        if let (Some(url), Some(key)) = (&s.url, &s.key) {
            eps.push(Endpoint {
                label: PERSONAL_LABEL.into(),
                url: url.clone(),
                key: key.clone(),
                team: false,
                deadline: ms(s.deadline_ms.as_deref(), DEFAULT_DEADLINE_MS),
                scopes: s
                    .recall_scopes
                    .as_deref()
                    .unwrap_or_default()
                    .split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(str::to_string)
                    .collect(),
            });
        }
    }
    if mode.team() {
        let label = s
            .team_label
            .clone()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| "team".into());
        if let Some(why) = team_off(s.team_recall.as_deref(), cwd) {
            notes.push(format!("{label} skipped: {why}"));
        } else if let (Some(url), Some(key)) = (&s.team_url, &s.team_key) {
            eps.push(Endpoint {
                label,
                url: url.clone(),
                key: key.clone(),
                team: true,
                deadline: ms(s.team_deadline_ms.as_deref(), DEFAULT_TEAM_DEADLINE_MS),
                scopes: Vec::new(),
            });
        } else {
            notes.push(format!(
                "{label} skipped: MEM0RI4N_TEAM_URL or MEM0RI4N_TEAM_KEY missing"
            ));
        }
    }
    (eps, notes)
}

/// How one endpoint ended.
#[derive(Debug)]
pub enum Answer<T> {
    Done(T, Duration),
    Failed(String, Duration),
    /// No answer by its deadline; the thread is left behind.
    Late,
}

/// Run `work` once per endpoint, each in its own thread, and wait for each
/// at most its own deadline from `start`. A panic counts as a failure.
pub fn fan_out<T, F>(eps: &[Endpoint], start: Instant, work: F) -> Vec<Answer<T>>
where
    T: Send + 'static,
    F: Fn(Endpoint, Instant) -> Result<T, String> + Send + Sync + Clone + 'static,
{
    let (tx, rx) = mpsc::channel();
    for (i, ep) in eps.iter().enumerate() {
        let tx = tx.clone();
        let ep = ep.clone();
        let work = work.clone();
        let limit = start + ep.deadline;
        std::thread::spawn(move || {
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(ep, limit)))
                .unwrap_or_else(|_| Err("panic".into()));
            let _ = tx.send((i, out, start.elapsed()));
        });
    }
    drop(tx);
    let mut answers: Vec<Option<Answer<T>>> = eps.iter().map(|_| None).collect();
    loop {
        let open: Vec<usize> = (0..eps.len()).filter(|i| answers[*i].is_none()).collect();
        let Some(next) = open.iter().map(|i| start + eps[*i].deadline).min() else {
            break;
        };
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok((i, out, took)) => {
                if answers[i].is_none() && start + eps[i].deadline >= Instant::now() {
                    answers[i] = Some(match out {
                        Ok(v) => Answer::Done(v, took),
                        Err(e) => Answer::Failed(e, took),
                    });
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                for a in answers.iter_mut().filter(|a| a.is_none()) {
                    *a = Some(Answer::Failed("no answer".into(), start.elapsed()));
                }
            }
        }
        let now = Instant::now();
        for i in open {
            if answers[i].is_none() && start + eps[i].deadline <= now {
                answers[i] = Some(Answer::Late);
            }
        }
    }
    answers
        .into_iter()
        .map(|a| a.unwrap_or(Answer::Late))
        .collect()
}

/// How many of `personal` and `team` hits to show: 3 + 2, and a side's
/// unused slots go to the other side.
pub fn slots(personal: usize, team: usize) -> (usize, usize) {
    let p = personal.min(PERSONAL_SLOTS + TEAM_SLOTS.saturating_sub(team));
    let t = team.min(TEAM_SLOTS + PERSONAL_SLOTS.saturating_sub(personal));
    (p, t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            url: Some("http://127.0.0.1:9/mcp".into()),
            key: Some("pk".into()),
            team_url: Some("http://127.0.0.1:10/mcp".into()),
            team_key: Some("tk".into()),
            ..Settings::default()
        }
    }

    fn labels(eps: &[Endpoint]) -> Vec<&str> {
        eps.iter().map(|e| e.label.as_str()).collect()
    }

    #[test]
    fn modes_pick_endpoints() {
        let mut s = settings();
        assert_eq!(labels(&plan(&s, None).0), ["personal"]);
        s.mode = Some("both".into());
        let (eps, notes) = plan(&s, None);
        assert_eq!(labels(&eps), ["personal", "team"]);
        assert!(notes.is_empty());
        assert_eq!(eps[0].deadline, Duration::from_millis(1500));
        assert_eq!(eps[1].deadline, Duration::from_millis(1500));
        s.mode = Some("team".into());
        s.team_label = Some("handbook".into());
        assert_eq!(labels(&plan(&s, None).0), ["handbook"]);
        s.mode = Some("weird".into());
        let (eps, notes) = plan(&s, None);
        assert_eq!(labels(&eps), ["personal"]);
        assert!(notes[0].contains("unknown"), "{notes:?}");
    }

    #[test]
    fn team_is_skipped_with_a_note_never_an_error() {
        let mut s = settings();
        s.mode = Some("both".into());
        s.team_key = None;
        let (eps, notes) = plan(&s, None);
        assert_eq!(labels(&eps), ["personal"]);
        assert!(notes[0].contains("MEM0RI4N_TEAM_KEY missing"), "{notes:?}");
        let mut s = settings();
        s.mode = Some("both".into());
        s.team_recall = Some("off".into());
        let (eps, notes) = plan(&s, None);
        assert_eq!(labels(&eps), ["personal"]);
        assert!(notes[0].contains("MEM0RI4N_TEAM_RECALL=off"));
        // Team mode never falls back to the personal endpoint.
        s.mode = Some("team".into());
        assert!(plan(&s, None).0.is_empty());
        // No MEM0RI4N_URL: no personal endpoint, not a default URL.
        let mut s = settings();
        s.url = None;
        assert!(plan(&s, None).0.is_empty());
    }

    #[test]
    fn deadlines_come_from_env_overrides() {
        let mut s = settings();
        s.mode = Some("both".into());
        s.deadline_ms = Some("120".into());
        s.team_deadline_ms = Some("junk".into());
        let eps = plan(&s, None).0;
        assert_eq!(eps[0].deadline, Duration::from_millis(120));
        assert_eq!(eps[1].deadline, Duration::from_millis(1500));
    }

    #[test]
    fn project_file_switches_team_recall() {
        let root = std::env::temp_dir().join(format!("m4n-switch-{}", std::process::id()));
        let deep = root.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        let mut s = settings();
        s.mode = Some("both".into());
        assert_eq!(labels(&plan(&s, Some(&deep)).0), ["personal", "team"]);
        std::fs::write(root.join(".mem0ri4n.json"), r#"{"team": false}"#).unwrap();
        let (eps, notes) = plan(&s, Some(&deep));
        assert_eq!(labels(&eps), ["personal"]);
        assert!(notes[0].contains("turns team recall off"), "{notes:?}");
        // The nearest file wins.
        std::fs::write(root.join("a/.mem0ri4n.json"), r#"{"team": true}"#).unwrap();
        assert_eq!(labels(&plan(&s, Some(&deep)).0), ["personal", "team"]);
        std::fs::write(root.join("a/.mem0ri4n.json"), "{not json").unwrap();
        let (eps, notes) = plan(&s, Some(&deep));
        assert_eq!(labels(&eps), ["personal"]);
        assert!(notes[0].contains("not a JSON object"), "{notes:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn slots_spill_over() {
        assert_eq!(slots(5, 5), (3, 2));
        assert_eq!(slots(5, 0), (5, 0));
        assert_eq!(slots(0, 5), (0, 5));
        assert_eq!(slots(1, 5), (1, 4));
        assert_eq!(slots(5, 1), (4, 1));
        assert_eq!(slots(2, 2), (2, 2));
    }

    fn ep(label: &str, ms: u64) -> Endpoint {
        Endpoint {
            label: label.into(),
            url: String::new(),
            key: String::new(),
            team: false,
            deadline: Duration::from_millis(ms),
            scopes: Vec::new(),
        }
    }

    #[test]
    fn recall_scopes_go_to_the_personal_endpoint_only() {
        let mut s = settings();
        s.mode = Some("both".into());
        s.team_url = Some("http://team/mcp".into());
        s.team_key = Some("tk".into());
        s.recall_scopes = Some(" home, docs ,,notes ".into());
        let (eps, _) = plan(&s, None);
        assert_eq!(eps[0].scopes, ["home", "docs", "notes"]);
        assert!(eps.iter().filter(|e| e.team).all(|e| e.scopes.is_empty()));
    }

    #[test]
    fn a_slow_endpoint_is_left_out_at_its_own_deadline() {
        let eps = [ep("fast", 300), ep("slow", 100)];
        let start = Instant::now();
        let out = fan_out(&eps, start, |e, _| {
            if e.label == "slow" {
                std::thread::sleep(Duration::from_secs(3));
            }
            Ok(e.label)
        });
        let waited = start.elapsed();
        assert!(
            matches!(&out[0], Answer::Done(l, _) if l == "fast"),
            "{out:?}"
        );
        assert!(matches!(out[1], Answer::Late), "{out:?}");
        assert!(waited < Duration::from_millis(250), "waited {waited:?}");
    }

    #[test]
    fn failures_and_panics_are_answers_not_waits() {
        let eps = [ep("err", 2000), ep("boom", 2000)];
        let start = Instant::now();
        let out: Vec<Answer<()>> = fan_out(&eps, start, |e, _| {
            assert!(e.label != "boom", "boom");
            Err("refused".into())
        });
        assert!(matches!(&out[0], Answer::Failed(m, _) if m == "refused"));
        assert!(matches!(&out[1], Answer::Failed(m, _) if m == "panic"));
        assert!(start.elapsed() < Duration::from_millis(500));
    }
}
