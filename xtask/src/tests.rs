use super::*;
use std::collections::BTreeSet;

fn case(text: &str) -> Case {
    Case::parse(text).unwrap().pop().unwrap()
}

#[test]
fn only_unsupported_assertions_are_skipped() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let upstream = root.join("upstream");
    let suite = root.join("local");
    let path = "selectors/case.json";
    write_cases(
        &upstream.join("groups").join(path),
        &Case::parse(
            r#"[
            {"expr":"$arr[$i][$j]","result":5},
            {"expr":"$unknown()","result":1},
            {"expr":"1","error":{"code":"T0001"}},
            {"expr":"2","error":{"code":"T0001","message":"bad input","position":1,"token":"x"}},
            {"expr":"3","error":{"code":"T0001","unknownErrorField":true}},
            {"expr":"4","result":0,"futureAssertion":true}
        ]"#,
        )?,
    )?;
    let summary = import(&suite, Plan::discover(&upstream, &suite)?)?;
    assert_eq!((summary.active, summary.skipped), (4, 2));
    let active = Case::read(&suite.join("groups").join(path))?;
    assert_eq!(active.len(), 4);
    assert_eq!(active[0].text("expr"), Some("$arr[$i][$j]"));
    let skipped = Case::read(&suite.join("skip").join(path))?;
    assert_eq!(skipped.len(), 2);
    assert_eq!(
        skipped[0].text("skipReason"),
        Some("the Rust harness does not check error.unknownErrorField")
    );
    assert_eq!(
        skipped[1].text("skipReason"),
        Some("the Rust harness does not check futureAssertion")
    );
    let retry = Plan::discover(&upstream, &suite)?;
    assert!(retry.pending.is_empty());
    assert!(retry.conflicts.is_empty());
    Ok(())
}

#[test]
fn preserves_unpaired_surrogates_and_data_order() -> Result<()> {
    let text = r#"{"expr":"$substring('a',0)","data":{"z":1,"a":2},"result":"b\ud800c"}"#;
    assert_eq!(serde_json::to_string(&case(text))?, text);
    Ok(())
}

#[test]
fn existing_classifications_are_preserved_and_changes_are_reported() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let upstream = tmp.path().canonicalize()?.join("upstream");
    let suite = tmp.path().join("local");
    let path = "function-sum/test.json";
    let companion = "function-sum/test.upstream.json";
    write_cases(
        &suite.join("groups").join(path),
        &[case(r#"{"expr":"1","result":1}"#)],
    )?;
    write_cases(
        &suite.join("skip").join(path),
        &[case(r#"{"expr":"2","result":2}"#)],
    )?;
    write_cases(
        &suite.join("groups").join(companion),
        &[case(r#"{"expr":"3","result":3}"#)],
    )?;
    write_cases(
        &upstream.join("groups").join(path),
        &Case::parse(
            r#"[
        {"result":1,"expr":"1","description":"changed metadata"},
        {"expr":"2","result":2},
        {"expr":"3","result":3},
        {"expr":"1","result":42},
        {"expr":"4","result":4}
    ]"#,
        )?,
    )?;

    let plan = Plan::discover(&upstream, &suite)?;
    assert_eq!(plan.conflicts, BTreeSet::from([PathBuf::from(path)]));
    assert_eq!(plan.pending.len(), 1);
    assert_eq!(plan.pending[0].destination, Path::new(companion));
    assert!(import(&suite, plan).is_err());
    assert_eq!(Case::read(&suite.join("groups").join(companion))?.len(), 1);
    Ok(())
}

#[test]
fn changed_assets_abort_even_for_an_existing_case() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    for suite in ["upstream", "local"] {
        let group = root.join(suite).join("groups/example");
        write_cases(
            &group.join("test.json"),
            &[case(r#"{"expr-file":"expr.jsonata","result":1}"#)],
        )?;
        fs::write(group.join("expr.jsonata"), suite)?;
    }
    let err = Plan::discover(&root.join("upstream"), &root.join("local"))
        .err()
        .expect("asset change");
    assert!(err.root_cause().to_string().contains("Upstream changed"));
    Ok(())
}

#[test]
fn fixture_assets_must_stay_inside_the_suite() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let upstream = tmp.path().canonicalize()?;
    write_cases(
        &upstream.join("groups/example/test.json"),
        &[case(r#"{"expr-file":"../outside.jsonata","result":1}"#)],
    )?;
    let err = Plan::discover(&upstream, &upstream.join("local"))
        .err()
        .expect("invalid asset name");
    assert!(err
        .root_cause()
        .to_string()
        .contains("Unsupported asset name"));
    Ok(())
}
