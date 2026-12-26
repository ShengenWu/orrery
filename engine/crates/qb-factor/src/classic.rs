use std::{path::Path, sync::LazyLock};

use anyhow::{Result, ensure};
use qb_data::MarketPanel;
use qb_schema::{FactorSource, FactorSpec, Timeframe};
use serde::{Deserialize, Serialize};

const PREFIX: &str = "classic.";
const VERSION: &str = "1.0.0";
static CATALOG: LazyLock<Vec<Entry>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("classic/catalog.json"))
        .expect("valid embedded classic catalog")
});

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Explanation {
    pub zh: String,
    pub zh_hant: String,
    pub en: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Supported,
    Unsupported,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Entry {
    pub library: String,
    pub id: String,
    pub name: String,
    pub formula_original: String,
    pub expression: Option<String>,
    pub explanation: Explanation,
    pub fields: Vec<String>,
    pub citation: String,
    pub status: Status,
    pub reason: Option<String>,
}

pub fn entries() -> &'static [Entry] {
    &CATALOG
}

pub fn find(library: &str, id: &str) -> Option<&'static Entry> {
    entries()
        .iter()
        .find(|entry| entry.library == library && entry.id == id)
}

pub fn for_factor_id(id: &str) -> Option<&'static Entry> {
    let (library, id) = id.strip_prefix(PREFIX)?.split_once('.')?;
    find(library, id)
}

impl Entry {
    pub fn factor_id(&self) -> String {
        format!("{PREFIX}{}.{}", self.library, self.id)
    }

    pub fn matches(&self, factor: &FactorSpec) -> bool {
        matches!(&factor.source, FactorSource::Dsl { expression } if Some(expression) == self.expression.as_ref())
    }

    pub fn factor(&self, workspace: &Path) -> Result<FactorSpec> {
        ensure!(
            self.status == Status::Supported,
            "{} {} is unsupported: {}",
            self.library,
            self.id,
            self.reason.as_deref().unwrap_or_default(),
        );
        let mut factor = FactorSpec {
            id: self.factor_id(),
            name: self.name.clone(),
            version: VERSION.into(),
            category: self.library.clone(),
            source: FactorSource::Dsl {
                expression: self
                    .expression
                    .clone()
                    .expect("supported entry has a formula"),
            },
            tags: vec!["classic".into(), self.library.clone()],
            description: format!(
                "{}\n\nSource: {} {} — {}\nFormula: {}",
                self.explanation.en, self.library, self.id, self.citation, self.formula_original,
            ),
            created_by: "Orrery".into(),
            requires: Vec::new(),
            scope: None,
            coverage: None,
            parent_factor_id: None,
        };
        crate::enrich_factor(&mut factor, workspace)?;
        Ok(factor)
    }
}

pub fn check_panel(panel: &MarketPanel, spec: &FactorSpec) -> Result<()> {
    let Some(entry) = for_factor_id(&spec.id) else {
        return Ok(());
    };
    if !entry.matches(spec) {
        return Ok(());
    }
    ensure!(
        panel.timeframe == Timeframe::D1,
        "classic factors require daily bars"
    );
    if entry.fields.iter().any(|field| field == "vwap") {
        ensure!(
            panel.has_vwap
                && !panel.vwap_filled.iter().any(|&filled| filled)
                && panel.close.iter().zip(&panel.vwap).all(|(&close, &vwap)| {
                    !close.is_finite() || (vwap.is_finite() && vwap > 0.0)
                }),
            "classic factor '{}' is unsupported for this panel: native vwap is missing; close-filled vwap is ineligible",
            spec.id,
        );
    }
    Ok(())
}
