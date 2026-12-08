//! The per-project team switch, shared by the prompt recall
//! (`mem0ri4n-recall`) and the team MCP bridge (`mem0ri4n-connect`): both
//! send the user's text to the team server, so one rule decides for both.
//!
//! Off when `MEM0RI4N_TEAM_RECALL=off`, or when the first `.mem0ri4n.json` up
//! from the cwd says `{"team": false}`. A file that cannot be read or does
//! not parse as a JSON object also turns team off, because the switch exists
//! to keep a project's text on the machine.

use std::path::Path;

/// Why team access is off here, or `None` when it is on.
pub fn team_off(team_recall: Option<&str>, cwd: Option<&Path>) -> Option<String> {
    if team_recall.map(str::trim) == Some("off") {
        return Some("MEM0RI4N_TEAM_RECALL=off".into());
    }
    for dir in cwd?.ancestors() {
        let file = dir.join(".mem0ri4n.json");
        let text = match std::fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Some(format!("{}: unreadable ({e}), team off", file.display())),
        };
        return match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Object(m)) => (m.get("team")
                == Some(&serde_json::Value::Bool(false)))
            .then(|| ".mem0ri4n.json turns team recall off here".into()),
            _ => Some(format!("{}: not a JSON object, team off", file.display())),
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_and_nearest_file_decide() {
        let root = std::env::temp_dir().join(format!("m4n-teamoff-{}", std::process::id()));
        let deep = root.join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(team_off(None, Some(&deep)), None);
        assert_eq!(team_off(None, None), None);
        assert!(team_off(Some(" off "), None)
            .unwrap()
            .contains("MEM0RI4N_TEAM_RECALL"));
        std::fs::write(root.join(".mem0ri4n.json"), r#"{"team": false}"#).unwrap();
        assert!(team_off(None, Some(&deep))
            .unwrap()
            .contains("turns team recall off"));
        std::fs::write(root.join("a/.mem0ri4n.json"), r#"{"team": true}"#).unwrap();
        assert_eq!(team_off(None, Some(&deep)), None);
        std::fs::write(root.join("a/.mem0ri4n.json"), "[1]").unwrap();
        assert!(team_off(None, Some(&deep))
            .unwrap()
            .contains("not a JSON object"));
        let _ = std::fs::remove_dir_all(root);
    }
}
