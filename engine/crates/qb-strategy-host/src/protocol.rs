use anyhow::{Result, ensure};
use arrow_schema::{DataType, Field, Schema, SchemaRef, TimeUnit};
use qb_schema::{Timeframe, TradeSide};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub const PROTOCOL_VERSION: u32 = 1;
pub const IN_UNIVERSE_COLUMN_FEATURE: &str = "in_universe_column";
pub const IN_UNIVERSE_COLUMN: &str = "in_universe";
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const MAX_PARAMS_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostMessage {
    Handshake(Handshake),
    Bar(BarHeader),
    End(End),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Handshake {
    pub protocol_version: u32,
    pub timeframe: Timeframe,
    pub symbols: Vec<String>,
    pub fields: Vec<String>,
    pub categorical_fields: Vec<String>,
    pub factors: Vec<String>,
    pub lookback_bars: usize,
    pub params: BTreeMap<String, Value>,
    pub seed: Option<u64>,
}

pub fn validate_params(params: &BTreeMap<String, Value>) -> Result<()> {
    let size = serde_json::to_vec(params)?.len();
    ensure!(
        size <= MAX_PARAMS_BYTES,
        "params occupy {size} bytes, maximum is {MAX_PARAMS_BYTES}"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BarHeader {
    pub bar_index: usize,
    /// Inclusive start and end indices of the Arrow stream when `stream` is true.
    pub bar_range: [usize; 2],
    pub stream: bool,
    pub positions: BTreeMap<String, PositionSnapshot>,
    pub portfolio: PortfolioSnapshot,
    pub membership_added: Vec<String>,
    pub membership_removed: Vec<String>,
    pub state: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    pub quantity: f64,
    pub weight: f64,
    pub avg_price: f64,
    /// Long (1), flat (0) or short (-1).
    pub side: i8,
    pub bars_held: usize,
    pub unrealized_return: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortfolioSnapshot {
    pub bar_label: String,
    pub nav: f64,
    pub cash: f64,
    pub drawdown: f64,
    pub gross: f64,
    pub net: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct End {
    pub final_bar_index: Option<usize>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkerMessage {
    HandshakeAck(HandshakeAck),
    TargetWeights {
        weights: BTreeMap<String, f64>,
        reasons: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_wakeup_bars: Option<usize>,
    },
    Orders {
        orders: Vec<StrategyOrder>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_wakeup_bars: Option<usize>,
    },
    EndAck(EndAck),
    Error {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeAck {
    pub protocol_version: u32,
    pub capability: StrategyCapability,
    pub declared_params: Vec<String>,
    pub code_version: Option<String>,
    pub packages: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyCapability {
    TargetWeights,
    Orders,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrategyOrder {
    pub id: String,
    pub symbol: String,
    pub side: TradeSide,
    pub quantity: f64,
    pub kind: StrategyOrderKind,
    pub tif: StrategyTimeInForce,
    pub oco_group: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StrategyOrderKind {
    Market,
    Stop { stop_price: f64 },
    Limit { limit_price: f64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyTimeInForce {
    NextBar,
    Gtc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EndAck {
    #[serde(default)]
    pub diagnostics: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepDecision {
    TargetWeights {
        weights: BTreeMap<String, f64>,
        reasons: BTreeMap<String, String>,
        next_wakeup_bars: Option<usize>,
    },
    Orders {
        orders: Vec<StrategyOrder>,
        next_wakeup_bars: Option<usize>,
    },
}

/// Long-table schema with the same `ts` types as `/api/v1/panel` and `qb-adapter-sdk`.
/// D1 and W1 use Date32. H4 uses a millisecond timestamp with timezone UTC.
pub fn bar_slice_schema(
    timeframe: Timeframe,
    fields: &[String],
    categorical_fields: &[String],
    factors: &[String],
    include_membership: bool,
) -> SchemaRef {
    let ts = match timeframe {
        Timeframe::D1 | Timeframe::W1 => DataType::Date32,
        Timeframe::H4 => DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
    };
    let mut columns = vec![
        Field::new("symbol", DataType::Utf8, false),
        Field::new("ts", ts, false),
    ];
    columns.extend(fields.iter().map(|name| {
        let data_type = if categorical_fields.contains(name) {
            DataType::Utf8
        } else {
            DataType::Float64
        };
        Field::new(name, data_type, true)
    }));
    columns.extend(
        factors
            .iter()
            .map(|name| Field::new(name, DataType::Float64, true)),
    );
    if include_membership {
        columns.push(Field::new(IN_UNIVERSE_COLUMN, DataType::Boolean, false));
    }
    Arc::new(Schema::new(columns))
}

pub fn validate_decision(
    decision: &StepDecision,
    capability: StrategyCapability,
    known_symbols: &BTreeSet<String>,
    has_rebalance_config: bool,
) -> Result<()> {
    let known_symbol = |symbol: &str| -> Result<()> {
        ensure!(known_symbols.contains(symbol), "unknown symbol '{symbol}'");
        Ok(())
    };
    let next_wakeup = match decision {
        StepDecision::TargetWeights {
            weights,
            reasons,
            next_wakeup_bars,
        } => {
            ensure!(
                capability == StrategyCapability::TargetWeights,
                "expected orders capability"
            );
            for (symbol, weight) in weights {
                known_symbol(symbol)?;
                ensure!(weight.is_finite(), "weight for '{symbol}' must be finite");
            }
            for symbol in reasons.keys() {
                known_symbol(symbol)?;
            }
            next_wakeup_bars
        }
        StepDecision::Orders {
            orders,
            next_wakeup_bars,
        } => {
            ensure!(
                capability == StrategyCapability::Orders,
                "expected target_weights capability"
            );
            for order in orders {
                known_symbol(&order.symbol)?;
                ensure!(
                    order.quantity.is_finite() && order.quantity > 0.0,
                    "order '{}' quantity must be finite and positive",
                    order.id
                );
                let price = match order.kind {
                    StrategyOrderKind::Market => continue,
                    StrategyOrderKind::Stop { stop_price } => stop_price,
                    StrategyOrderKind::Limit { limit_price } => limit_price,
                };
                ensure!(
                    price.is_finite() && price > 0.0,
                    "order '{}' price must be finite and positive",
                    order.id
                );
            }
            next_wakeup_bars
        }
    };
    if let Some(bars) = next_wakeup {
        ensure!(
            !has_rebalance_config,
            "next_wakeup_bars conflicts with rebalance_config"
        );
        ensure!(*bars >= 1, "next_wakeup_bars must be at least 1");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn round_trip<T>(value: &T, tag: &str) -> Value
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let wire = serde_json::to_value(value).unwrap();
        assert_eq!(wire["type"], tag);
        assert_eq!(&serde_json::from_value::<T>(wire.clone()).unwrap(), value);
        wire
    }

    fn order() -> StrategyOrder {
        StrategyOrder {
            id: "stop-a".into(),
            symbol: "A".into(),
            side: TradeSide::Sell,
            quantity: 2.0,
            kind: StrategyOrderKind::Stop { stop_price: 12.0 },
            tif: StrategyTimeInForce::Gtc,
            oco_group: Some("exit-a".into()),
            reason: "protect".into(),
        }
    }

    #[test]
    fn host_messages_use_type_tags_and_flat_payloads() {
        let hello = HostMessage::Handshake(Handshake {
            protocol_version: PROTOCOL_VERSION,
            timeframe: Timeframe::H4,
            symbols: vec!["A".into()],
            fields: vec!["close".into(), "sector".into()],
            categorical_fields: vec!["sector".into()],
            factors: vec!["mom".into()],
            lookback_bars: 5,
            params: BTreeMap::from([("lambda".into(), json!(0.5))]),
            seed: Some(42),
        });
        let wire = round_trip(&hello, "handshake");
        assert_eq!(wire["timeframe"], "4h");
        assert_eq!(wire["params"], json!({"lambda": 0.5}));

        let bar = HostMessage::Bar(BarHeader {
            bar_index: 7,
            bar_range: [2, 7],
            stream: true,
            positions: BTreeMap::from([(
                "A".into(),
                PositionSnapshot {
                    symbol: None,
                    quantity: 2.0,
                    weight: 0.5,
                    avg_price: 12.0,
                    side: 1,
                    bars_held: 2,
                    unrealized_return: None,
                },
            )]),
            portfolio: PortfolioSnapshot {
                bar_label: "2026-06-01".into(),
                nav: 48.0,
                cash: 24.0,
                drawdown: 0.0,
                gross: 0.5,
                net: 0.5,
            },
            membership_added: vec!["A".into()],
            membership_removed: vec![],
            state: BTreeMap::from([("vol".into(), json!(0.12))]),
        });
        let wire = round_trip(&bar, "bar");
        assert_eq!(wire["bar_range"], json!([2, 7]));
        assert!(wire["positions"]["A"].get("symbol").is_none());
        round_trip(
            &HostMessage::End(End {
                final_bar_index: Some(7),
                reason: "complete".into(),
            }),
            "end",
        );
        assert!(
            serde_json::from_value::<HostMessage>(json!({"final_bar_index": 7, "reason": "done"}))
                .is_err()
        );
    }

    #[test]
    fn worker_messages_use_type_tags_and_optional_defaults() {
        let ack = WorkerMessage::HandshakeAck(HandshakeAck {
            protocol_version: PROTOCOL_VERSION,
            capability: StrategyCapability::TargetWeights,
            declared_params: vec!["lambda".into()],
            code_version: Some("sha".into()),
            packages: vec!["pyarrow==24.0.0".into()],
            features: vec![IN_UNIVERSE_COLUMN_FEATURE.into()],
        });
        assert_eq!(
            round_trip(&ack, "handshake_ack")["capability"],
            "target_weights"
        );

        let weights = WorkerMessage::TargetWeights {
            weights: BTreeMap::from([("A".into(), 0.5)]),
            reasons: BTreeMap::from([("A".into(), "rank".into())]),
            next_wakeup_bars: None,
        };
        assert!(
            round_trip(&weights, "target_weights")
                .get("next_wakeup_bars")
                .is_none()
        );
        let orders = WorkerMessage::Orders {
            orders: vec![order()],
            next_wakeup_bars: Some(2),
        };
        let wire = round_trip(&orders, "orders");
        assert_eq!(
            wire["orders"][0]["kind"],
            json!({"type": "stop", "stop_price": 12.0})
        );
        assert_eq!(wire["orders"][0]["tif"], "gtc");
        assert_eq!(wire["orders"][0]["side"], "sell");
        assert_eq!(wire["next_wakeup_bars"], 2);
        let orders_without_wakeup = WorkerMessage::Orders {
            orders: vec![],
            next_wakeup_bars: None,
        };
        assert!(
            round_trip(&orders_without_wakeup, "orders")
                .get("next_wakeup_bars")
                .is_none()
        );
        assert_eq!(
            serde_json::from_value::<WorkerMessage>(json!({"type": "end_ack"})).unwrap(),
            WorkerMessage::EndAck(EndAck {
                diagnostics: BTreeMap::new()
            })
        );
        round_trip(
            &WorkerMessage::EndAck(EndAck {
                diagnostics: BTreeMap::from([("rows".into(), json!(3))]),
            }),
            "end_ack",
        );
        round_trip(
            &WorkerMessage::Error {
                error: "bad state".into(),
            },
            "error",
        );
    }

    #[test]
    fn params_limit_counts_serialized_bytes() {
        let params = |length| BTreeMap::from([("p".into(), Value::String("a".repeat(length)))]);
        let overhead = serde_json::to_vec(&params(0)).unwrap().len();
        validate_params(&params(MAX_PARAMS_BYTES - overhead)).unwrap();
        assert!(validate_params(&params(MAX_PARAMS_BYTES + 1 - overhead)).is_err());
    }

    #[test]
    fn arrow_schema_matches_panel_types_for_each_timeframe() {
        for (frame, ts) in [
            (Timeframe::D1, DataType::Date32),
            (Timeframe::W1, DataType::Date32),
            (
                Timeframe::H4,
                DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            ),
        ] {
            let schema = bar_slice_schema(
                frame,
                &["close".into(), "sector".into()],
                &["sector".into()],
                &["mom".into()],
                false,
            );
            assert_eq!(
                schema.as_ref(),
                &Schema::new(vec![
                    Field::new("symbol", DataType::Utf8, false),
                    Field::new("ts", ts, false),
                    Field::new("close", DataType::Float64, true),
                    Field::new("sector", DataType::Utf8, true),
                    Field::new("mom", DataType::Float64, true),
                ])
            );
        }
    }

    #[test]
    fn legacy_ack_preserves_schema_ipc_bytes() {
        let ack = serde_json::from_str::<WorkerMessage>(
            r#"{"type":"handshake_ack","protocol_version":1,"capability":"target_weights",
                "declared_params":[],"code_version":null,"packages":[]}"#,
        )
        .unwrap();
        let WorkerMessage::HandshakeAck(ack) = ack else {
            panic!("expected handshake_ack");
        };
        assert!(ack.features.is_empty());
        let schema = bar_slice_schema(
            Timeframe::D1,
            &["close".into(), "sector".into()],
            &["sector".into()],
            &["mom".into()],
            ack.features
                .iter()
                .any(|feature| feature == IN_UNIVERSE_COLUMN_FEATURE),
        );
        let original = Schema::new(vec![
            Field::new("symbol", DataType::Utf8, false),
            Field::new("ts", DataType::Date32, false),
            Field::new("close", DataType::Float64, true),
            Field::new("sector", DataType::Utf8, true),
            Field::new("mom", DataType::Float64, true),
        ]);
        let ipc = |schema: &Schema| {
            let mut bytes = Vec::new();
            let mut writer = arrow_ipc::writer::StreamWriter::try_new(&mut bytes, schema).unwrap();
            writer.finish().unwrap();
            bytes
        };
        assert_eq!(ipc(&schema), ipc(&original));
    }

    #[test]
    fn rejects_invalid_weights_reasons_capabilities_and_wakeups() {
        let known = BTreeSet::from(["A".into()]);
        let weights =
            |symbol: &str, weight, reason: &str, next_wakeup_bars| StepDecision::TargetWeights {
                weights: BTreeMap::from([(symbol.into(), weight)]),
                reasons: BTreeMap::from([(reason.into(), "entry".into())]),
                next_wakeup_bars,
            };
        let valid = weights("A", -0.4, "A", None);
        let capability = StrategyCapability::TargetWeights;
        validate_decision(&valid, capability, &known, true).unwrap();
        assert!(validate_decision(&valid, StrategyCapability::Orders, &known, false).is_err());
        for invalid in [
            weights("B", 0.4, "A", None),
            weights("A", 0.4, "B", None),
            weights("A", f64::NAN, "A", None),
            weights("A", f64::INFINITY, "A", None),
            weights("A", 0.4, "A", Some(0)),
        ] {
            assert!(
                validate_decision(&invalid, capability, &known, false).is_err(),
                "{invalid:?}"
            );
        }
        let wakeup = weights("A", 0.4, "A", Some(1));
        validate_decision(&wakeup, capability, &known, false).unwrap();
        assert!(validate_decision(&wakeup, capability, &known, true).is_err());
    }

    #[test]
    fn rejects_invalid_order_symbols_sizes_and_prices() {
        let known = BTreeSet::from(["A".into()]);
        let decision = |order| StepDecision::Orders {
            orders: vec![order],
            next_wakeup_bars: None,
        };
        let valid = decision(order());
        let capability = StrategyCapability::Orders;
        validate_decision(&valid, capability, &known, false).unwrap();
        assert!(
            validate_decision(&valid, StrategyCapability::TargetWeights, &known, false).is_err()
        );
        assert!(
            validate_decision(
                &decision(StrategyOrder {
                    symbol: "B".into(),
                    ..order()
                }),
                capability,
                &known,
                false
            )
            .is_err()
        );
        for value in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            for invalid in [
                StrategyOrder {
                    quantity: value,
                    ..order()
                },
                StrategyOrder {
                    kind: StrategyOrderKind::Stop { stop_price: value },
                    ..order()
                },
                StrategyOrder {
                    kind: StrategyOrderKind::Limit { limit_price: value },
                    ..order()
                },
            ] {
                assert!(validate_decision(&decision(invalid), capability, &known, false).is_err());
            }
        }
    }
}
