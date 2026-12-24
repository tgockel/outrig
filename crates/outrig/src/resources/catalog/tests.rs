use super::*;
use crate::resources::admission::tests::Fixture;

#[test]
fn seeds_humans_and_agents_have_distinct_removal_authority_and_generations() {
    let f = Fixture::new();
    let slot = ResourceSpec::new("docs", "/docs", vec![f.path("home")], f.dir.path()).unwrap();
    let mut catalog = SourceCatalog::new(std::slice::from_ref(&slot)).unwrap();
    let (seed, _) = catalog
        .add("docs", f.admission.admit_seed(&slot, 0).unwrap())
        .unwrap();
    let (human, _) = catalog
        .add(
            "docs",
            f.admission.admit_human(&f.path("allowed-other")).unwrap(),
        )
        .unwrap();
    let (agent, generation) = catalog
        .add("docs", f.admission.admit_agent(&f.path("allowed")).unwrap())
        .unwrap();
    assert_eq!(
        catalog
            .sources("docs")
            .unwrap()
            .iter()
            .map(|e| e.0)
            .collect::<Vec<_>>(),
        vec![agent, human, seed]
    );
    assert!(
        catalog
            .add("docs", f.admission.admit_agent(&f.path("allowed")).unwrap())
            .is_err()
    );
    for id in [seed, human] {
        assert!(catalog.remove(id, RequesterClass::Agent).is_err());
    }
    let before = catalog.revision();
    assert!(matches!(
        catalog.remove(agent, RequesterClass::Agent).unwrap(),
        RemovalResult::Revoked { .. }
    ));
    assert!(catalog.check_revision(before).is_err());
    assert_eq!(
        catalog
            .source(agent, generation)
            .unwrap_err()
            .raw_os_error(),
        Some(nix::libc::ESTALE)
    );
    assert_eq!(
        catalog.remove(agent, RequesterClass::Agent).unwrap(),
        RemovalResult::AlreadyRevoked
    );
    assert!(
        catalog
            .remove(SourceId(9999), RequesterClass::Human)
            .is_err()
    );
    let (new, new_generation) = catalog
        .add("docs", f.admission.admit_agent(&f.path("allowed")).unwrap())
        .unwrap();
    assert!(new > agent);
    assert_ne!(new_generation, generation);
    assert!(catalog.source(new, generation).is_err());
}

#[test]
fn unions_merge_directories_until_a_file_cuts_off_lower_layers() {
    let dir = |n| LayerEntry {
        source: SourceId(n),
        kind: EntryKind::Directory,
    };
    let file = LayerEntry {
        source: SourceId(3),
        kind: EntryKind::File,
    };
    let bad = LayerEntry {
        source: SourceId(4),
        kind: EntryKind::Unsupported,
    };
    assert_eq!(select_entry(&[]), UnionEntry::Missing);
    assert_eq!(
        select_entry(&[dir(5), dir(4), file, dir(2)]),
        UnionEntry::Directories(vec![SourceId(5), SourceId(4)])
    );
    assert_eq!(select_entry(&[file, dir(2)]), UnionEntry::File(SourceId(3)));
    assert_eq!(select_entry(&[bad, file]), UnionEntry::Refused);
    assert_eq!(
        select_entry(&[dir(5), bad, dir(2)]),
        UnionEntry::Directories(vec![SourceId(5)])
    );
}

#[test]
fn the_grant_limit_includes_revoked_ids_and_never_evicts_them() {
    let f = Fixture::new();
    let spec = ResourceSpec::new("docs", "/docs", vec![], f.dir.path()).unwrap();
    let mut catalog = SourceCatalog::new(&[spec]).unwrap();
    for n in 1..=4096 {
        catalog.grants.insert(
            SourceId(n),
            Grant {
                slot: "docs".into(),
                generation: SourceGeneration(n),
                class: RequesterClass::Agent,
                source: None,
                identity: (0, n),
            },
        );
    }
    assert!(
        catalog
            .add("docs", f.admission.admit_agent(&f.path("allowed")).unwrap())
            .unwrap_err()
            .to_string()
            .contains("limit")
    );
    assert_eq!(catalog.grants.len(), 4096);
    assert_eq!(
        catalog.remove(SourceId(1), RequesterClass::Agent).unwrap(),
        RemovalResult::AlreadyRevoked
    );
}

#[test]
fn read_admission_rechecks_protected_state_even_for_existing_grants() {
    let f = Fixture::new();
    let slot = ResourceSpec::new("docs", "/docs", vec![], f.dir.path()).unwrap();
    let mut catalog = SourceCatalog::new(&[slot]).unwrap();
    let (id, generation) = catalog
        .add("docs", f.admission.admit_agent(&f.path("allowed")).unwrap())
        .unwrap();
    assert!(catalog.source(id, generation).is_ok());
    std::fs::rename(f.path("state"), f.path("previous-state")).unwrap();
    std::fs::create_dir(f.path("state")).unwrap();
    assert!(catalog.source(id, generation).is_err());
}

#[test]
fn unlinking_the_backing_file_and_empty_root_does_not_retarget_or_revoke_an_open_file() {
    use std::io::Read;
    use std::path::Path;
    let f = Fixture::new();
    std::fs::write(f.path("allowed/file"), b"admitted bytes").unwrap();
    let slot = ResourceSpec::new("docs", "/docs", vec![], f.dir.path()).unwrap();
    let mut catalog = SourceCatalog::new(&[slot]).unwrap();
    let (id, generation) = catalog
        .add("docs", f.admission.admit_agent(&f.path("allowed")).unwrap())
        .unwrap();
    let mut file = catalog
        .source(id, generation)
        .unwrap()
        .open_relative(Path::new("file"))
        .unwrap();
    std::fs::remove_file(f.path("allowed/file")).unwrap();
    std::fs::remove_dir(f.path("allowed")).unwrap();
    assert!(catalog.source(id, generation).is_ok());
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "admitted bytes");
    catalog.remove(id, RequesterClass::Human).unwrap();
    assert_eq!(
        catalog.source(id, generation).unwrap_err().raw_os_error(),
        Some(nix::libc::ESTALE)
    );
}

#[test]
fn prepared_publication_uses_cached_identities_without_filesystem_validation() {
    let f = Fixture::new();
    let slot = ResourceSpec::new("docs", "/docs", vec![], f.dir.path()).unwrap();
    let mut catalog = SourceCatalog::new(&[slot]).unwrap();
    let first = PreparedSource::new(f.admission.admit_agent(&f.path("allowed")).unwrap()).unwrap();
    let second =
        PreparedSource::new(f.admission.admit_human(&f.path("allowed-other")).unwrap()).unwrap();
    catalog.publish_prepared("docs", &first).unwrap();
    // Make a repeated protection check fail. Publication is strictly in-memory; reads still
    // recheck protection and therefore cannot serve a now-invalid source.
    std::fs::rename(f.path("runtime"), f.path("old-runtime")).unwrap();
    std::fs::create_dir(f.path("runtime")).unwrap();
    assert!(second.source.check().is_err());
    let (id, generation) = catalog.publish_prepared("docs", &second).unwrap();
    assert!(catalog.source(id, generation).is_err());
    assert!(
        catalog
            .publish_prepared("docs", &first)
            .unwrap_err()
            .to_string()
            .contains("already granted")
    );
    assert!(catalog.publish_prepared("absent", &second).is_err());
}
