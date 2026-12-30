// Synthetic local registry for tests. No installed entities or user configuration are read.
pub(crate) fn seed_registry(directory: &std::path::Path) {
    let group = directory.join("groups/exmachina");
    std::fs::create_dir_all(group.join("agents")).unwrap();
    std::fs::create_dir_all(group.join("prompts")).unwrap();
    std::fs::create_dir_all(directory.join("agents/machina")).unwrap();
    let definition = |id: &str, prompt: &str| {
        serde_json::json!({
            "identifier": id, "name": id, "domain": "synthetic",
            "description": "Isolated test agent", "tier": "unit", "promptFile": prompt
        })
    };
    for (file, value) in [
        (
            group.join("agents/orchestrator.json"),
            definition("orchestrator", "orchestrator.md"),
        ),
        (
            directory.join("agents/machina/agent.json"),
            definition("machina", "machina/PROMPT.md"),
        ),
    ] {
        if !file.exists() {
            std::fs::write(file, serde_json::to_vec(&value).unwrap()).unwrap();
        }
    }
    if !group.join("prompts/orchestrator.md").exists() {
        std::fs::write(
            group.join("prompts/orchestrator.md"),
            "Synthetic test coordinator.",
        )
        .unwrap();
    }
    if !directory.join("agents/machina/PROMPT.md").exists() {
        std::fs::write(
            directory.join("agents/machina/PROMPT.md"),
            "Synthetic test agent.",
        )
        .unwrap();
    }
}
