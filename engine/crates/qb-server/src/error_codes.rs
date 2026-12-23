use qb_data::{
    SourceDisabledError,
    panel::InvalidWindow,
    registry::{RegistrationKind, RegistrationLookupError},
    sources::PanelLoadError,
};
use qb_dsl::DslError;
use qb_schema::SourceStatus;
use std::collections::BTreeMap;

pub(crate) fn classify(error: &anyhow::Error) -> Option<(&'static str, BTreeMap<String, String>)> {
    let (code, params) = if let Some(error) = error.downcast_ref::<RegistrationLookupError>() {
        match error.kind {
            RegistrationKind::Source => (
                "source_not_registered",
                vec![("source_id", error.id.clone())],
            ),
            RegistrationKind::Universe => (
                "universe_not_registered",
                vec![("universe_id", error.id.clone())],
            ),
        }
    } else if let Some(error) = error.downcast_ref::<SourceDisabledError>() {
        let status = match error.status {
            SourceStatus::Active => "active",
            SourceStatus::Conflict => "conflict",
            SourceStatus::Unavailable => "unavailable",
        };
        (
            "source_disabled",
            vec![
                ("source_id", error.source_id.clone()),
                ("status", status.into()),
            ],
        )
    } else if error.is::<super::subprocess::Untrusted>() {
        ("workspace_untrusted", vec![])
    } else if error.is::<qb_store::OosBudgetExceeded>() {
        ("oos_budget_exceeded", vec![])
    } else if let Some(error) = error.downcast_ref::<DslError>() {
        match error {
            DslError::Lex { .. } => ("dsl_syntax", vec![("detail", error.to_string())]),
            DslError::Parse(detail) => ("dsl_syntax", vec![("detail", detail.clone())]),
            DslError::UnknownSymbol(name) | DslError::UnknownFieldName(name) => {
                ("dsl_unknown_identifier", vec![("name", name.clone())])
            }
            DslError::LookaheadForbidden(detail) => {
                ("dsl_lookahead", vec![("detail", detail.clone())])
            }
            DslError::Arity {
                func,
                expected,
                got,
            } => (
                "dsl_arity",
                vec![
                    ("name", func.clone()),
                    ("expected", expected.to_string()),
                    ("got", got.to_string()),
                ],
            ),
            DslError::WindowArgumentType { func } => {
                ("dsl_type_mismatch", vec![("detail", func.clone())])
            }
            _ => return None,
        }
    } else if let Some(error) = error.downcast_ref::<PanelLoadError>() {
        match error {
            PanelLoadError::TimeframeRequired { source_id, .. } => {
                ("timeframe_required", vec![("source_id", source_id.clone())])
            }
            PanelLoadError::FinerTimeframe {
                timeframe,
                frequency,
                ..
            } => (
                "timeframe_finer_than_source",
                vec![
                    ("timeframe", timeframe.to_string()),
                    ("frequency", frequency.clone()),
                ],
            ),
            PanelLoadError::EmptyUniverse { universe_id } => (
                "universe_empty_in_window",
                vec![("universe_id", universe_id.clone())],
            ),
            PanelLoadError::NoBars {
                source_id,
                universe_id,
                ..
            } => (
                "no_bars",
                vec![
                    ("source_id", source_id.clone()),
                    ("universe_id", universe_id.clone()),
                ],
            ),
            PanelLoadError::MissingField {
                source_id, field, ..
            } => (
                "field_not_found",
                vec![("source_id", source_id.clone()), ("field", field.clone())],
            ),
        }
    } else if let Some(error) = error.downcast_ref::<InvalidWindow>() {
        (
            "invalid_window",
            vec![("start", error.start.clone()), ("end", error.end.clone())],
        )
    } else if error.is::<qb_backtest::BacktestCancelled>() {
        ("preview_superseded", vec![])
    } else {
        return None;
    };
    Some((
        code,
        params
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    ))
}

#[cfg(test)]
#[path = "../tests/w4a/error_codes.rs"]
mod tests;
