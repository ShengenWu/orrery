use std::sync::Arc;

use arrow_array::{ArrayRef, Date32Array, Float64Array, RecordBatch, StringArray};
use arrow_schema::DataType;
use qb_adapter_sdk::validate::{StreamValidator, validate_description};
use qb_adapter_sdk::{
    Adapter, Bar, BarSink, InstrumentEntry, NaturalOrder, REQUIRED_FIELDS, ReadRequest,
    SourceDescription, Ts, days_since_epoch, read_collect, resolve_fields,
};

fn description() -> SourceDescription {
    SourceDescription {
        kind: Default::default(),
        market: "US".into(),
        frequency: "1d".into(),
        timezone: "America/New_York".into(),
        currency: "USD".into(),
        adjustment: "raw".into(),
        fields: REQUIRED_FIELDS
            .iter()
            .map(|name| name.to_string())
            .collect(),
        categorical_fields: vec![],
        natural_order: NaturalOrder::ByTime,
        memberships: vec![],
    }
}

#[test]
fn rejects_invalid_categorical_declarations() {
    let cases: &[(&[&str], &[&str], &str)] = &[
        (&["sector"], &["sector"], "sector"),
        (&[], &["sector", "sector"], "sector"),
        (&["close"], &[], "close"),
        (&[], &["symbol"], "symbol"),
        (&[], &["ts"], "ts"),
        (&[], &["open"], "open"),
        (&[], &["high"], "high"),
        (&[], &["low"], "low"),
        (&[], &["close"], "close"),
        (&[], &["volume"], "volume"),
        (&[], &["vwap"], "vwap"),
        (&[], &["amount"], "amount"),
        (&[], &["dividend"], "dividend"),
        (&[], &["split_ratio"], "split_ratio"),
        (&[], &["ret"], "ret"),
        (&[], &["adv20"], "adv20"),
        (&["symbol"], &[], "symbol"),
        (&["ts"], &[], "ts"),
    ];
    for &(extra_numeric, categories, column) in cases {
        let mut desc = description();
        desc.fields
            .extend(extra_numeric.iter().map(|name| name.to_string()));
        desc.categorical_fields = categories.iter().map(|name| name.to_string()).collect();

        let issues = validate_description(&desc);
        assert!(
            issues.iter().any(|issue| {
                issue.rule == "categorical_field" && issue.column.as_deref() == Some(column)
            }),
            "numeric additions {extra_numeric:?}, categorical declarations {categories:?}: {issues:?}"
        );
    }
}

#[test]
fn reports_wrong_arrow_types_for_categorical_and_numeric_columns() {
    let mut desc = description();
    desc.fields.push("book".into());
    desc.categorical_fields.push("sector".into());
    assert!(validate_description(&desc).is_empty());

    let Ts::Date(date) = Ts::date(2024, 1, 2) else {
        unreachable!()
    };
    let number: ArrayRef = Arc::new(Float64Array::from(vec![10.0]));
    let text: ArrayRef = Arc::new(StringArray::from(vec!["Tech"]));
    for (column, wrong_array, expected) in [
        ("sector", number, DataType::Utf8),
        ("book", text.clone(), DataType::Float64),
        ("open", text, DataType::Float64),
    ] {
        let actual = format!("{:?}", wrong_array.data_type());
        let batch = RecordBatch::try_from_iter([
            (
                "symbol",
                Arc::new(StringArray::from(vec!["US:A"])) as ArrayRef,
            ),
            (
                "ts",
                Arc::new(Date32Array::from(vec![days_since_epoch(date)])) as ArrayRef,
            ),
            (column, wrong_array),
        ])
        .unwrap();
        let req = ReadRequest {
            fields: vec![column.into()],
            ..Default::default()
        };
        let mut validator = StreamValidator::default();
        validator.check_batch(&desc, &req, &batch);
        let expected = format!("{expected:?}");
        assert!(
            validator.issues.iter().any(|issue| {
                issue.rule == "column_type"
                    && issue.column.as_deref() == Some(column)
                    && issue.expected == expected
                    && issue.actual == actual
            }),
            "wrong Arrow type for {column}: {:?}",
            validator.issues
        );
    }
}

struct CategoricalAdapter;

impl Adapter for CategoricalAdapter {
    fn describe(&self) -> anyhow::Result<SourceDescription> {
        let mut desc = description();
        desc.fields.push("book".into());
        desc.categorical_fields.push("sector".into());
        Ok(desc)
    }

    fn instruments(&self) -> anyhow::Result<Vec<InstrumentEntry>> {
        Ok(vec![])
    }

    fn read(&self, _req: &ReadRequest, sink: &mut BarSink) -> anyhow::Result<()> {
        sink.push_with_categories(
            "US:A",
            Ts::date(2024, 1, 2),
            &Bar::ohlcv(10.0, 10.0, 10.0, 10.0, 100.0),
            |field| (field == "book").then_some(5.0),
            |field| (field == "sector").then_some("Tech"),
        )
    }
}

#[test]
fn legacy_empty_field_request_returns_only_numeric_data_columns() {
    let adapter = CategoricalAdapter;
    let desc = adapter.describe().unwrap();
    let req: ReadRequest = serde_json::from_str(r#"{"fields":[]}"#).unwrap();
    assert_eq!(resolve_fields(&desc, &req).unwrap(), desc.fields);

    let batches = read_collect(&adapter, &desc, &req).unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].num_rows(), 1);
    let schema = batches[0].schema();
    let expected = [("symbol", &DataType::Utf8), ("ts", &DataType::Date32)]
        .into_iter()
        .chain(
            desc.fields
                .iter()
                .map(|name| (name.as_str(), &DataType::Float64)),
        )
        .collect::<Vec<_>>();
    let actual = schema
        .fields()
        .iter()
        .map(|field| (field.name().as_str(), field.data_type()))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
}

#[test]
fn legacy_describe_json_defaults_to_no_categorical_fields() {
    let desc: SourceDescription = serde_json::from_str(
        r#"{
        "market": "US", "frequency": "1d", "timezone": "America/New_York",
        "currency": "USD", "adjustment": "raw",
        "fields": ["open", "high", "low", "close", "volume"],
        "natural_order": "by_time", "memberships": []
    }"#,
    )
    .unwrap();
    assert_eq!(desc.fields, REQUIRED_FIELDS);
    assert!(desc.categorical_fields.is_empty());
    assert!(validate_description(&desc).is_empty());
}
