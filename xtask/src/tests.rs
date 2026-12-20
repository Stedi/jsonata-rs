use super::*;

fn builtins() -> Builtins {
    Builtins(BTreeMap::from([
        ("sum".into(), true),
        ("toMillis".into(), true),
        ("missing".into(), false),
    ]))
}

fn case(text: &str) -> Case {
    Case::parse(text).unwrap().pop().unwrap()
}

const FAILS: fn(&Case) -> Result<Option<String>> = |_| Ok(Some("failed on WASI".into()));

#[test]
fn implemented_function_failures_stay_active() -> Result<()> {
    for (group, json) in [
        (
            "function-missing",
            r##"{"function":"#$sum","expr":"1","result":2}"##,
        ),
        ("function-tomillis", r#"{"expr":"1","result":2}"#),
        ("hof-sum", r#"{"expr":"1","result":2}"#),
        (
            "other",
            r#"{"expr":"(/* comment */ $sum([1]))","result":2}"#,
        ),
    ] {
        assert_eq!(
            builtins().classify(&mut case(json), group, None, FAILS)?,
            Outcome::Failed {
                function: if group == "function-tomillis" {
                    "toMillis"
                } else {
                    "sum"
                }
                .into(),
                reason: "failed on WASI".into(),
            }
        );
    }
    Ok(())
}

#[test]
fn expression_file_can_identify_the_function() -> Result<()> {
    let file = tempfile::NamedTempFile::new()?;
    fs::write(file.path(), "$sum([])")?;
    let mut fixture = case(r#"{"expr-file":"example.jsonata","result":5}"#);
    assert!(matches!(
        builtins().classify(&mut fixture, "other", Some(file.path()), FAILS)?,
        Outcome::Failed { function, .. } if function == "sum"
    ));
    Ok(())
}

#[test]
fn only_failures_are_skipped_for_missing_functions() -> Result<()> {
    let mut fixture = case(r#"{"expr":"$sum([])","result":0}"#);
    let group = "function-missing";
    assert_eq!(
        builtins().classify(&mut fixture, group, None, |_| Ok(None))?,
        Outcome::Passed
    );
    assert_eq!(
        builtins().classify(&mut fixture, group, None, FAILS)?,
        Outcome::Skipped("failed on WASI".into())
    );
    Ok(())
}

#[test]
fn unsupported_assertions_are_never_counted_as_passing() -> Result<()> {
    for json in [
        r#"{"expr":"$sum([])","error":{"code":"T0001","message":"bad input"}}"#,
        r#"{"expr":"$sum([])","result":0,"futureAssertion":true}"#,
    ] {
        let outcome = builtins().classify(&mut case(json), "function-sum", None, |_| {
            panic!("unsupported case ran")
        })?;
        assert!(matches!(outcome, Outcome::Skipped(_)));
    }
    Ok(())
}

#[test]
fn expected_errors_are_strict_before_the_probe() -> Result<()> {
    for json in [
        r#"{"expr":"1","code":"T0001"}"#,
        r#"{"expr":"1","error":{"code":"T0001"}}"#,
    ] {
        let mut fixture = case(json);
        let original = fixture.keys()?;
        builtins().classify(&mut fixture, "other", None, |probe| {
            assert_eq!(serde_json::to_value(probe)?["strictExpectedError"], true);
            Ok(None)
        })?;
        assert_eq!(fixture.keys()?, original);
    }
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
    assert_eq!(plan.pending[0].index, 5);
    assert_eq!(plan.pending[0].destination, Path::new(companion));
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
