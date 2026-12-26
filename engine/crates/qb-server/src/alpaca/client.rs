use chrono::{DateTime, NaiveDate, Utc};
use reqwest::{
    Client, StatusCode, Url,
    header::{HeaderMap, HeaderValue, RETRY_AFTER},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{collections::BTreeMap, time::Duration};
use tokio::{sync::Mutex, time::Instant};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Failure {
    Authentication,
    RateLimited,
    Service,
    InvalidResponse,
    Symbol,
    Empty,
    AllSymbolsFailed,
    Storage,
    SourceConflict,
}

impl Failure {
    pub(super) fn global(self) -> bool {
        !matches!(self, Self::Symbol | Self::Empty)
    }
}

// Header values are sensitive, and upstream responses and transport errors
// never cross the client boundary.
pub(super) struct Credentials(HeaderMap);

impl Credentials {
    pub(super) fn new(key_id: &str, secret_key: &str) -> Option<Self> {
        let sensitive = |text: &str| {
            if text.is_empty()
                || text.len() > 256
                || !text.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return None;
            }
            let mut value = HeaderValue::from_str(text).ok()?;
            value.set_sensitive(true);
            Some(value)
        };
        let mut headers = HeaderMap::new();
        headers.insert("apca-api-key-id", sensitive(key_id)?);
        headers.insert("apca-api-secret-key", sensitive(secret_key)?);
        Some(Self(headers))
    }

    pub(super) fn safe_page_token(&self, token: &str) -> bool {
        token.len() <= 2048
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_+/=".contains(&byte))
            && self
                .0
                .values()
                .all(|value| value.to_str().is_ok_and(|secret| !token.contains(secret)))
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Account {
    #[default]
    Paper,
    Live,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq, Serialize)]
pub(super) enum Frequency {
    #[default]
    #[serde(rename = "1d")]
    Daily,
    #[serde(rename = "1m")]
    Minute,
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "15m")]
    FifteenMinutes,
}

impl Frequency {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::Daily => "1d",
            Self::Minute => "1m",
            Self::FiveMinutes => "5m",
            Self::FifteenMinutes => "15m",
        }
    }

    fn alpaca(self) -> &'static str {
        match self {
            Self::Daily => "1Day",
            Self::Minute => "1Min",
            Self::FiveMinutes => "5Min",
            Self::FifteenMinutes => "15Min",
        }
    }

    pub(super) fn minutes(self) -> Option<i64> {
        match self {
            Self::Daily => None,
            Self::Minute => Some(1),
            Self::FiveMinutes => Some(5),
            Self::FifteenMinutes => Some(15),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Asset {
    pub(super) id: Option<String>,
    pub(super) symbol: String,
}

#[derive(Deserialize)]
pub(super) struct Session {
    pub(super) date: NaiveDate,
    pub(super) open: String,
    pub(super) close: String,
}

#[derive(Deserialize)]
pub(super) struct VendorBar {
    pub(super) t: DateTime<Utc>,
    pub(super) o: f64,
    pub(super) h: f64,
    pub(super) l: f64,
    pub(super) c: f64,
    pub(super) v: f64,
    pub(super) vw: Option<f64>,
}

#[derive(Deserialize)]
pub(super) struct Page {
    pub(super) bars: Option<BTreeMap<String, Vec<VendorBar>>>,
    pub(super) next_page_token: Option<String>,
}

pub(super) struct AlpacaClient {
    client: Client,
    data_host: Url,
    paper_host: Url,
    live_host: Url,
    next_request: Mutex<Instant>,
    pace: Duration,
}

impl AlpacaClient {
    pub(super) fn new() -> anyhow::Result<Self> {
        Self::with_hosts(
            Url::parse("https://data.alpaca.markets")?,
            Url::parse("https://paper-api.alpaca.markets")?,
            Url::parse("https://api.alpaca.markets")?,
            Duration::from_millis(320),
        )
    }

    pub(super) fn with_hosts(
        data_host: Url,
        paper_host: Url,
        live_host: Url,
        pace: Duration,
    ) -> anyhow::Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(25))
            .build()?;
        Ok(Self {
            client,
            data_host,
            paper_host,
            live_host,
            next_request: Mutex::new(Instant::now()),
            pace,
        })
    }

    fn trading_host(&self, account: Account) -> &Url {
        match account {
            Account::Paper => &self.paper_host,
            Account::Live => &self.live_host,
        }
    }

    pub(super) async fn calendar(
        &self,
        credentials: &Credentials,
        account: Account,
        start: NaiveDate,
        end: NaiveDate,
    ) -> Result<Vec<Session>, Failure> {
        self.get(
            credentials,
            self.trading_host(account),
            "/v2/calendar",
            &[("start", start.to_string()), ("end", end.to_string())],
            false,
        )
        .await
    }

    pub(super) async fn assets(
        &self,
        credentials: &Credentials,
        account: Account,
    ) -> Result<Vec<Asset>, Failure> {
        self.get(
            credentials,
            self.trading_host(account),
            "/v2/assets",
            &[
                ("status", "active".into()),
                ("asset_class", "us_equity".into()),
            ],
            false,
        )
        .await
    }

    pub(super) async fn bars(
        &self,
        credentials: &Credentials,
        symbols: &str,
        frequency: Frequency,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        page: Option<&str>,
    ) -> Result<Page, Failure> {
        let mut query = vec![
            ("symbols", symbols.into()),
            ("timeframe", frequency.alpaca().into()),
            ("start", start.to_rfc3339()),
            ("end", end.to_rfc3339()),
            ("feed", "sip".into()),
            ("adjustment", "raw".into()),
            ("asof", "-".into()),
            ("limit", "10000".into()),
        ];
        if let Some(token) = page {
            query.push(("page_token", token.into()));
        }
        self.get(
            credentials,
            &self.data_host,
            "/v2/stocks/bars",
            &query,
            true,
        )
        .await
    }

    async fn get<T: DeserializeOwned>(
        &self,
        credentials: &Credentials,
        host: &Url,
        path: &str,
        query: &[(&str, String)],
        bars: bool,
    ) -> Result<T, Failure> {
        let url = host.join(path).map_err(|_| Failure::Service)?;
        for attempt in 0..4 {
            {
                let mut next = self.next_request.lock().await;
                tokio::time::sleep_until(*next).await;
                *next = Instant::now() + self.pace;
            }
            let response = self
                .client
                .get(url.clone())
                .query(query)
                .headers(credentials.0.clone())
                .send()
                .await;
            let backoff = Duration::from_secs(1 << attempt);
            let (failure, wait) = match response {
                Ok(response) => match response.status() {
                    status if status.is_success() => {
                        return response.json().await.map_err(|_| Failure::InvalidResponse);
                    }
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                        return Err(Failure::Authentication);
                    }
                    StatusCode::TOO_MANY_REQUESTS => (
                        Failure::RateLimited,
                        retry_delay(response.headers())
                            .unwrap_or(backoff)
                            .max(backoff),
                    ),
                    status if status.is_server_error() => (Failure::Service, backoff),
                    StatusCode::BAD_REQUEST
                    | StatusCode::NOT_FOUND
                    | StatusCode::UNPROCESSABLE_ENTITY
                        if bars =>
                    {
                        return Err(Failure::Symbol);
                    }
                    _ => return Err(Failure::InvalidResponse),
                },
                Err(_) => (Failure::Service, backoff),
            };
            if failure == Failure::RateLimited {
                let mut next = self.next_request.lock().await;
                *next = (*next).max(Instant::now() + wait);
            }
            if attempt == 3 || wait > Duration::from_secs(60) {
                return Err(failure);
            }
            tokio::time::sleep(wait).await;
        }
        unreachable!()
    }
}

fn retry_delay(headers: &HeaderMap) -> Option<Duration> {
    let now = Utc::now();
    let retry_after = headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            value
                .parse::<u64>()
                .ok()
                .map(Duration::from_secs)
                .or_else(|| {
                    let then = DateTime::parse_from_rfc2822(value).ok()?;
                    (then.with_timezone(&Utc) - now).to_std().ok()
                })
        });
    let reset = headers
        .get("x-ratelimit-reset")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| {
            let then = DateTime::from_timestamp(value.parse().ok()?, 0)?;
            (then - now).to_std().ok()
        });
    retry_after
        .into_iter()
        .chain(reset)
        .max()
        .map(|delay| delay.min(Duration::from_secs(900)))
}
