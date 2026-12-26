use qb_data::{CategoricalColumn, MarketPanel};
use qb_factor::classic::{Entry, Status, entries, find};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::Write,
    process::{Command, Stdio},
};

fn fixture() -> MarketPanel {
    let times = 430;
    let symbols = 8;
    let mut open = Vec::new();
    let mut close = Vec::new();
    let mut high = Vec::new();
    let mut low = Vec::new();
    let mut volume = Vec::new();
    let mut vwap = Vec::new();
    let mut members = Vec::new();
    for t in 0..times {
        for s in 0..symbols {
            let trend = 15.0 + 2.5 * s as f64 + 0.017 * t as f64;
            let swing = ((t * t + 23 * s + t * s * 13) % 107) as f64 / 18.0;
            let c = trend + swing;
            let o = c + ((3 * t + s * s) % 19) as f64 / 13.0 - 0.7;
            let missing = (60..65).contains(&t) && s == 2 || (t * 11 + s * 7) % 191 == 190;
            let tie = (25..41).contains(&t);
            let quiet = (141..165).contains(&t) && s == 3;
            open.push(if missing { f64::NAN } else { o });
            close.push(if missing {
                f64::NAN
            } else if quiet {
                17.0 + t as f64 * 1e-7
            } else if tie {
                15.0 + s as f64
            } else {
                c
            });
            high.push(if missing {
                f64::NAN
            } else if tie {
                25.0 + s as f64
            } else {
                c.max(o) + 0.8
            });
            low.push(if missing {
                f64::NAN
            } else if tie {
                12.0 + s as f64
            } else {
                c.min(o) - 0.8
            });
            volume.push(if missing {
                f64::NAN
            } else if tie {
                500.0 + s as f64 * 100.0
            } else {
                1200.0 + ((t * t + s * 71 + t * s * 11) % 451) as f64 * 7.0
            });
            vwap.push(if missing {
                f64::NAN
            } else {
                (c * 2.0 + o) / 3.0 + 0.12
            });
            members.push(t % 21 != 0 || s > 1);
        }
    }
    let mut panel = MarketPanel::from_prices(
        (0..times).map(|t| format!("day-{t}")).collect(),
        (0..symbols).map(|s| format!("US:S{s}")).collect(),
        open,
        close,
        vec![0.2; times * symbols],
        members,
    );
    panel.high = high;
    panel.low = low;
    panel.vwap = vwap;
    panel.has_vwap = true;
    panel.volume = volume;
    panel.extra.insert(
        "amount".into(),
        panel
            .vwap
            .iter()
            .zip(&panel.volume)
            .enumerate()
            .map(|(i, (v, q))| if i % 29 == 13 { f64::NAN } else { v * q })
            .collect(),
    );
    panel.extra.insert(
        "market_cap".into(),
        panel
            .close
            .iter()
            .enumerate()
            .map(|(i, v)| v * (100.0 + (i % symbols) as f64))
            .collect(),
    );
    for (field, groups) in [("sector", 2), ("industry", 2), ("subindustry", 3)] {
        panel.categorical.insert(
            field.into(),
            CategoricalColumn {
                dict: (0..groups).map(|g| format!("G{g}")).collect(),
                codes: (0..times * symbols)
                    .map(|i| (i % symbols % groups) as u32)
                    .collect(),
            },
        );
    }
    panel
}

#[test]
fn catalog_metadata_is_complete_and_derived_fields_match() {
    let mut seen = HashSet::new();
    for entry in entries() {
        assert!(seen.insert((&entry.library, &entry.id)));
        assert!(!entry.formula_original.is_empty());
        assert!(!entry.name.is_empty());
        assert!(!entry.explanation.zh.is_empty());
        assert!(!entry.explanation.zh_hant.is_empty());
        assert!(!entry.explanation.en.is_empty());
        assert!(entry.citation.contains("https://"));
        assert_eq!(entry.status == Status::Supported, entry.reason.is_none());
        if entry.status == Status::Supported {
            let expr = entry.expression.as_ref().unwrap();
            let analysis = qb_dsl::analyze(expr)
                .unwrap_or_else(|e| panic!("{} {}: {e}", entry.library, entry.id));
            assert_eq!(
                entry.fields, analysis.requires,
                "{} {}",
                entry.library, entry.id
            );
            assert!(!analysis.uses_state);
        }
    }
    assert_eq!(entries().len(), 419);
    assert_eq!(
        entries().iter().filter(|r| r.library == "alpha101").count(),
        101
    );
    assert_eq!(
        entries().iter().filter(|r| r.library == "alpha158").count(),
        158
    );
    assert_eq!(
        entries().iter().filter(|r| r.library == "alpha191").count(),
        160
    );
    assert!(find("alpha191", "190").is_none());
    assert!(find("Alpha101", "1").is_none());
    assert!(find("alpha158", "beta5").is_none());
}

#[test]
fn candidates_match_the_published_formulas_pointwise() {
    let panel = fixture();
    let oracle_python = std::env::var_os("QB_PYTHON").unwrap_or_else(|| "python3".into());
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/classic_reference.py");
    let mut process = Command::new(oracle_python)
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    let mut fields = serde_json::Map::new();
    for name in [
        "open",
        "high",
        "low",
        "close",
        "vwap",
        "volume",
        "market_cap",
        "amount",
    ] {
        fields.insert(name.into(), json!(panel.field(name).unwrap()));
    }
    for name in ["sector", "industry", "subindustry"] {
        fields.insert(name.into(), json!(panel.categorical[name].codes));
    }
    let mut eval_errors = Vec::new();
    let inputs: Vec<_> = entries().iter().filter_map(|entry: &Entry| {
        let expr = entry.expression.as_ref()?;
        match qb_dsl::eval(&panel, expr) {
            Ok(actual) => Some(json!({
                "library": entry.library, "id": entry.id, "formula": entry.formula_original, "actual": actual,
            })),
            Err(error) => {
                eval_errors.push((entry, error));
                None
            }
        }
    }).collect();
    let request = json!({"panel": {"fields": fields, "member": panel.member, "symbols": panel.n_symbols()}, "rows": inputs});
    process
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&request).unwrap())
        .unwrap();
    let output = process.wait_with_output().unwrap();
    assert!(output.status.success(), "{:?}", output.status);
    let evidence: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(evidence.len(), inputs.len());
    if let Some(path) = std::env::var_os("QB_CLASSIC_EVIDENCE") {
        let extra: Vec<_> = eval_errors.iter().map(|(entry, error)| json!({
            "id": entry.id, "library": entry.library, "ok": false, "dsl_error": error.to_string(),
        })).collect();
        std::fs::write(
            path,
            serde_json::to_vec_pretty(&evidence.iter().chain(extra.iter()).collect::<Vec<_>>())
                .unwrap(),
        )
        .unwrap();
    }
    let mut failures = Vec::new();
    for result in &evidence {
        let entry = find(
            result["library"].as_str().unwrap(),
            result["id"].as_str().unwrap(),
        )
        .unwrap();
        if entry.status == Status::Supported && result["ok"] != true {
            failures.push(result.to_string());
        }
    }
    for (entry, error) in eval_errors {
        if entry.status == Status::Supported {
            failures.push(format!("{} {}: {error}", entry.library, entry.id));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
