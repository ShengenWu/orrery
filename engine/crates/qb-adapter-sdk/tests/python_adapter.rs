#![cfg(unix)]

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use arrow_array::{Array, Date32Array, Float64Array, StringArray, TimestampMillisecondArray};
use chrono::NaiveDate;
use qb_adapter_sdk::client::AdapterProcess;
use qb_adapter_sdk::validate::{validate_batches, validate_description};
use qb_adapter_sdk::{NaturalOrder, ReadRequest, bar_schema_with_categories, days_since_epoch};
use serde_json::json;

fn python_with_pyarrow() -> Option<PathBuf> {
    let python = env::var_os("QB_PYTHON")
        .map(PathBuf::from)
        .or_else(|| {
            let stock =
                PathBuf::from(env::var_os("HOME")?).join("miniconda3/envs/stock/bin/python");
            stock.is_file().then_some(stock)
        })
        .unwrap_or_else(|| PathBuf::from("python3"));
    let output = match Command::new(&python)
        .args([
            "-B",
            "-c",
            "import platform, sys, pyarrow; print(sys.executable, platform.python_version(), 'PyArrow', pyarrow.__version__)",
        ])
        .output()
    {
        Ok(output) => output,
        Err(error) if python == Path::new("python3") && error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipping qb-adapter-sdk Python integration: python3 not found");
            return None;
        }
        Err(error) => panic!("could not run {}: {error}", python.display()),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && stderr.contains("No module named 'pyarrow'") {
        eprintln!(
            "skipping qb-adapter-sdk Python integration: {} has no PyArrow",
            python.display()
        );
        return None;
    }
    assert!(output.status.success(), "{}: {stderr}", python.display());
    eprintln!(
        "running qb-adapter-sdk Python integration with {}",
        String::from_utf8_lossy(&output.stdout).trim()
    );
    Some(python)
}

#[test]
fn python_adapter_matches_rust_protocol() {
    let Some(python) = python_with_pyarrow() else {
        return;
    };
    let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../sdk/python");
    let leading = vec![
        format!("PYTHONPATH={}", sdk.join("src").display()),
        "PYTHONDONTWRITEBYTECODE=1".into(),
        python.to_str().unwrap().into(),
        sdk.join("examples/sample_adapter.py")
            .to_str()
            .unwrap()
            .into(),
    ];
    let path = env::temp_dir();
    let date = NaiveDate::from_ymd_opt(2024, 1, 3).unwrap();

    for (frequency, daily, bars_per_day) in [("1d", true, 1), ("4h", false, 2)] {
        let mut adapter = AdapterProcess::spawn_with_credentials(
            Path::new("/usr/bin/env"),
            &leading,
            path.to_str().unwrap(),
            &[("frequency".into(), "1d".into())],
            if daily { Default::default() } else { json!({"frequency":frequency}).as_object().unwrap().clone() },
        )
        .unwrap();
        let desc = adapter.describe().unwrap();
        assert_eq!(desc.frequency, frequency);
        assert_eq!(desc.natural_order, NaturalOrder::BySymbol);
        assert_eq!(desc.categorical_fields, ["sector"]);
        assert_eq!(desc.memberships, ["core"]);
        assert_eq!(
            desc.fields,
            ["open", "high", "low", "close", "volume", "pe"]
        );
        assert!(validate_description(&desc).is_empty());

        let instruments = adapter.instruments().unwrap();
        assert_eq!(instruments.len(), 2);
        for (entry, (symbol, shortable)) in instruments
            .iter()
            .zip([("US:AAPL", false), ("US:MSFT", true)])
        {
            assert_eq!(entry.symbol, symbol);
            assert_eq!(entry.start, "2024-01-02");
            assert_eq!(entry.end, "2024-01-04");
            assert_eq!(entry.lot_size, Some(100.0));
            assert_eq!(entry.tick_size, Some(0.01));
            assert_eq!(entry.multiplier, Some(1.0));
            assert_eq!(entry.margin_rate, Some(0.5));
            assert_eq!(entry.shortable, Some(shortable));
        }
        let membership = adapter.membership("core").unwrap();
        assert_eq!(membership.len(), 2);
        assert_eq!(membership[0].symbol, "US:AAPL");
        assert_eq!(membership[0].start, "2024-01-02");
        assert_eq!(membership[0].end, None);
        assert_eq!(membership[1].symbol, "US:MSFT");
        assert_eq!(membership[1].start, "2024-01-03");
        assert_eq!(membership[1].end.as_deref(), Some("2024-01-04"));

        let full = ReadRequest {
            fields: desc
                .fields
                .iter()
                .chain(&desc.categorical_fields)
                .cloned()
                .collect(),
            ..Default::default()
        };
        let batches = adapter.read(&full).unwrap();
        let schema = bar_schema_with_categories(daily, &full.fields, &desc.categorical_fields);
        assert!(batches.iter().all(|batch| batch.schema() == schema));
        let (rows, issues) = validate_batches(&desc, &full, &batches);
        assert_eq!(rows, 6 * bars_per_day);
        assert!(issues.is_empty(), "{frequency}: {issues:?}");
        let symbols: Vec<_> = batches
            .iter()
            .flat_map(|batch| {
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
            })
            .collect();
        assert_eq!(
            &symbols[..3 * bars_per_day],
            vec![Some("US:AAPL"); 3 * bars_per_day]
        );
        assert_eq!(
            &symbols[3 * bars_per_day..],
            vec![Some("US:MSFT"); 3 * bars_per_day]
        );

        let filtered = ReadRequest {
            symbols: Some(vec!["US:MSFT".into()]),
            start: Some("2024-01-03".into()),
            end: Some("2024-01-03".into()),
            fields: vec!["sector".into(), "pe".into(), "close".into()],
        };
        let filtered_batches = adapter.read(&filtered).unwrap();
        let filtered_schema =
            bar_schema_with_categories(daily, &filtered.fields, &desc.categorical_fields);
        assert_eq!(filtered_batches.len(), 1);
        let batch = &filtered_batches[0];
        assert_eq!(batch.schema(), filtered_schema);
        let (rows, issues) = validate_batches(&desc, &filtered, &filtered_batches);
        assert_eq!(rows, bars_per_day);
        assert!(issues.is_empty(), "{frequency}: {issues:?}");
        assert_eq!(batch.column(2).null_count(), rows);
        let pe = batch
            .column(3)
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert_eq!(pe.values().as_ref(), vec![24.0; rows]);
        if daily {
            let ts = batch
                .column(1)
                .as_any()
                .downcast_ref::<Date32Array>()
                .unwrap();
            assert_eq!(ts.values().as_ref(), &[days_since_epoch(date)]);
        } else {
            let ts = batch
                .column(1)
                .as_any()
                .downcast_ref::<TimestampMillisecondArray>()
                .unwrap();
            let expected = [14, 18].map(|hour| {
                date.and_hms_opt(hour, 30, 0)
                    .unwrap()
                    .and_utc()
                    .timestamp_millis()
            });
            assert_eq!(ts.values().as_ref(), &expected);
        }

        let empty = ReadRequest {
            symbols: Some(vec![]),
            ..Default::default()
        };
        assert!(adapter.read(&empty).unwrap().is_empty());
        assert_eq!(adapter.describe().unwrap().frequency, frequency);
        eprintln!(
            "verified AdapterProcess {frequency}: {rows} filtered rows, Rust schema and validator"
        );
    }
}
