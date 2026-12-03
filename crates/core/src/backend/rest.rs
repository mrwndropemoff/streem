//! The two requests sync makes to the backend's REST API (PostgREST): push rows, pull rows.

use std::sync::Arc;

use serde_json::Value;

use super::BackendConfig;
use super::auth::{Auth, TokenError};

/// Why a request gave no rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestError {
    /// The server could not be reached, or answered 5xx.
    Offline,
    /// The server refuses the saved session; it is gone.
    Rejected,
    /// No one is signed in.
    SignedOut,
    /// The server answered, but refused the request (4xx).
    Failed,
}

pub(crate) struct Rest {
    client: reqwest::Client,
    config: BackendConfig,
    auth: Arc<Auth>,
}

impl Rest {
    pub(crate) fn new(client: reqwest::Client, config: BackendConfig, auth: Arc<Auth>) -> Rest {
        Rest {
            client,
            config,
            auth,
        }
    }

    /// Inserts the rows, or updates those whose `key` columns match one already there.
    pub(crate) async fn upsert(
        &self,
        table: &str,
        key: &[&str],
        rows: &[Value],
    ) -> Result<(), RestError> {
        let url = self.url(table, &[("on_conflict", key.join(","))])?;
        self.send(|token| {
            self.client
                .post(url.clone())
                .header("Prefer", "resolution=merge-duplicates,return=minimal")
                .bearer_auth(token)
                .json(rows)
        })
        .await
        .map(drop)
    }

    /// Up to 1000 rows, oldest change first, from `cursor` on (inclusive).
    pub(crate) async fn select(
        &self,
        table: &str,
        cursor: Option<&str>,
    ) -> Result<Vec<Value>, RestError> {
        let mut query = vec![
            ("select", "*".to_string()),
            ("order", "server_updated_at.asc".to_string()),
            ("limit", "1000".to_string()),
        ];
        if let Some(cursor) = cursor {
            query.push(("server_updated_at", format!("gte.{cursor}")));
        }
        let url = self.url(table, &query)?;
        let response = self
            .send(|token| self.client.get(url.clone()).bearer_auth(token))
            .await?;
        response.json().await.map_err(|_| RestError::Failed)
    }

    /// The address of a table, with the query encoded.
    fn url(&self, table: &str, query: &[(&str, String)]) -> Result<reqwest::Url, RestError> {
        let base = format!("{}/rest/v1/{table}", self.config.url);
        reqwest::Url::parse_with_params(&base, query).map_err(|_| RestError::Failed)
    }

    /// Sends the request with the access token. On 401 the token is refreshed and the request
    /// sent once more.
    async fn send(
        &self,
        build: impl Fn(&str) -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, RestError> {
        let token = self.auth.access_token().await.map_err(token_error)?;
        let mut response = self.try_once(&build, &token).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            let token = self.auth.refreshed_token().await.map_err(token_error)?;
            response = self.try_once(&build, &token).await?;
        }
        let status = response.status();
        if status.is_server_error() {
            Err(RestError::Offline)
        } else if status.is_success() {
            Ok(response)
        } else {
            Err(RestError::Failed)
        }
    }

    async fn try_once(
        &self,
        build: &impl Fn(&str) -> reqwest::RequestBuilder,
        token: &str,
    ) -> Result<reqwest::Response, RestError> {
        build(token)
            .header("apikey", &self.config.key)
            .send()
            .await
            .map_err(|_| RestError::Offline)
    }
}

fn token_error(error: TokenError) -> RestError {
    match error {
        TokenError::SignedOut => RestError::SignedOut,
        TokenError::Rejected => RestError::Rejected,
        TokenError::Unavailable => RestError::Offline,
    }
}
