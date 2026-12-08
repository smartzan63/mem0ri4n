//! An openai-compatible provider without `OPENAI_BASE_URL` must refuse to start
//! instead of falling back to a third-party endpoint.

#[test]
fn openai_compatible_without_base_url_refuses_to_start() {
    let dir = std::env::temp_dir().join(format!("mem0ri4n-nobase-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mem0ri4n"))
        .env("MEM0RI4N_DB_PATH", dir.join("t.db"))
        .env("MEM0RI4N_PORT", "0")
        .env("EMBEDDING_PROVIDER", "openai-compatible")
        .env("EMBEDDING_MODEL", "nomic-embed-text")
        .env_remove("OPENAI_BASE_URL")
        .env_remove("MEM0RI4N_KEYS")
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stderr).to_string() + &String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "started without a base URL: {text}");
    assert!(text.contains("requires OPENAI_BASE_URL"), "{text}");
}
