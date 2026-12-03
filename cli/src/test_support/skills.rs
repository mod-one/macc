//! Offline fixture sources preserve mandatory-skill behavior without a user cache.
pub(crate) fn local_mandatory_skill_fixtures(root: &std::path::Path) {
    let paths = macc_core::ProjectPaths::from_root(root);
    let mut catalog = macc_core::catalog::load_effective_skills_catalog(&paths).unwrap();
    catalog.entries.retain(|entry| entry.mandatory);
    let source = root.join(".macc/fixture-skills");
    for entry in &mut catalog.entries {
        let directory = source.join(&entry.id);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!(
                "---\nname: {}\ndescription: Offline adapter fixture\n---\nFixture content.\n",
                entry.id
            ),
        )
        .unwrap();
        entry.source.kind = macc_core::catalog::SourceKind::Local;
        entry.source.url = source.to_string_lossy().into_owned();
        entry.source.reference.clear();
        entry.source.checksum = None;
        entry.source.subpaths.clear();
        entry.selector.subpath = entry.id.clone();
        entry.availability = None;
    }
    catalog
        .save_atomically(&paths, &paths.project_skills_catalog_path())
        .unwrap();
}
