use std::borrow::Cow;
use std::fmt;

use reqwest::{Certificate, Client};
use serde::{Deserialize, Serialize};
use tracing::{debug, instrument};
use url::Url;


#[derive(Debug)]
pub enum Error {
    HttpClient(reqwest::Error),
    Json(serde_json::Error),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HttpClient(e) => write!(f, "HTTP client error: {}", e),
            Self::Json(e) => write!(f, "JSON parsing error: {}", e),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::HttpClient(e) => Some(e),
            Self::Json(e) => Some(e),
        }
    }
}
impl From<reqwest::Error> for Error {
    fn from(value: reqwest::Error) -> Self {
        Self::HttpClient(value)
    }
}
impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

#[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum AuthInfo {
    NoAuth,
    Bearer {
        token: String,
    },
    Basic {
        username: String,
        password: String,
    },
}
impl AuthInfo {
    pub fn apply_to_builder(&self, mut builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self {
            Self::NoAuth => {},
            Self::Bearer { token } => {
                builder = builder.bearer_auth(token);
            },
            Self::Basic { username, password } => {
                builder = builder.basic_auth(username, Some(password));
            },
        }
        builder
    }
}
impl fmt::Debug for AuthInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAuth => f
                .debug_struct("NoAuth")
                    .finish(),
            Self::Bearer { .. } => f
                .debug_struct("Bearer")
                    .field("token", &"[redacted]")
                    .finish(),
            Self::Basic { username, .. } => f
                .debug_struct("Basic")
                    .field("username", username)
                    .field("password", &"[redacted]")
                    .finish(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
struct SearchResponse {
    pub hits: SearchHitInfo,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
struct SearchHitInfo {
    pub hits: Vec<SearchHit>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
struct SearchHit {
    #[serde(rename = "_id")]
    pub id: String,

    #[serde(rename = "sort")]
    pub sort_key: serde_json::Value,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct DocumentToUpsert<'a> {
    pub id: Cow<'a, str>,
    pub value: Cow<'a, serde_json::Value>,
}
impl<'a> DocumentToUpsert<'a> {
    pub fn new_borrowed(id: &'a str, value: &'a serde_json::Value) -> Self {
        Self {
            id: Cow::Borrowed(id),
            value: Cow::Borrowed(value),
        }
    }

    pub fn new_owned(id: String, value: serde_json::Value) -> Self {
        Self {
            id: Cow::Owned(id),
            value: Cow::Owned(value),
        }
    }
}

pub struct ElasticClient {
    base_url: Url,
    auth_info: AuthInfo,
    client: reqwest::Client,
}
impl ElasticClient {
    pub fn new(
        base_url: Url,
        auth_info: AuthInfo,
        custom_tls_certs: Option<&[Certificate]>,
        use_system_tls_certs: bool,
    ) -> Self {
        let mut builder = Client::builder()
            .user_agent("elasticwave (github.com/RavuAlHemio/elasticwave)");
        match (custom_tls_certs, use_system_tls_certs) {
            (Some(certs), true) => {
                builder = builder
                    .tls_certs_merge(certs.into_iter().cloned());
            },
            (Some(certs), false) => {
                builder = builder
                    .tls_certs_only(certs.into_iter().cloned());
            },
            (None, true) => {
                // that's the default config
            },
            (None, false) => {
                // that's an empty list
                builder = builder
                    .tls_certs_only([]);
            },
        }
        let client = builder.build()
            .expect("failed to build client");
        Self {
            base_url,
            auth_info,
            client,
        }
    }

    #[instrument(skip(self))]
    pub async fn upsert_document(&self, index: &str, id: &str, body: serde_json::Value) -> Result<(), Error> {
        let mut put_url = self.base_url.clone();
        let mut put_path_segs = put_url.path_segments_mut()
            .expect("base URL does not have path segments");
        put_path_segs.push(index);
        put_path_segs.push("_doc");
        put_path_segs.push(id);
        drop(put_path_segs);

        let body_string = serde_json::to_string(&body)
            .expect("failed to JSON-encode JSON value?!");

        // off we go
        let mut builder = self.client
            .put(put_url);
        builder = self.auth_info.apply_to_builder(builder);
        let response_res = builder
            .header("Content-Type", "application/json")
            .body(body_string)
            .send().await;
        match response_res {
            Ok(resp) => {
                let status = resp.status();
                let err_res = resp.error_for_status_ref()
                    .map(drop)
                    .map_err(Error::HttpClient);
                if let Ok(value) = resp.text().await {
                    debug!("Elastic response: [{}] {}", status, value);
                }
                err_res
            },
            Err(e) => Err(Error::HttpClient(e))
        }
    }

    #[instrument(skip(self))]
    pub async fn upsert_multiple_documents(&self, index: &str, documents: &[DocumentToUpsert<'_>]) -> Result<(), Error> {
        let mut bulk_url = self.base_url.clone();
        let mut bulk_path_segs = bulk_url.path_segments_mut()
            .expect("base URL does not have path segments");
        bulk_path_segs.push(index);
        bulk_path_segs.push("_bulk");
        drop(bulk_path_segs);

        // assemble the body, which is a repeating sequence of lines of type A and B:
        // A: {"index":{"_id":"..."}}
        // B: {"key1":"value1","key2":42}
        // use assertions to ensure that none of the elements contains a newline character

        let mut buffer = Vec::new();
        let mut body_bytes = Vec::new();
        for document in documents {
            buffer.clear();
            let line_a_json = serde_json::json!({
                "index": { // "index" is meant as a verb here, as in "index this"
                    "_id": document.id,
                },
            });
            serde_json::to_writer(&mut buffer, &line_a_json)
                .expect("failed to serialize line-A serde_json::Value to JSON?!");
            assert_ne!(buffer.len(), 0);
            assert!(!buffer.contains(&0x0A));
            body_bytes.reserve(buffer.len() + 1);
            body_bytes.append(&mut buffer);
            body_bytes.push(0x0A);

            buffer.clear();
            // line B is just the document itself
            serde_json::to_writer(&mut buffer, &*document.value)
                .expect("failed to serialize line-B (document) serde_json::Value to JSON?!");
            assert_ne!(buffer.len(), 0);
            assert!(!buffer.contains(&0x0A));
            body_bytes.reserve(buffer.len() + 1);
            body_bytes.append(&mut buffer);
            body_bytes.push(0x0A);
        }

        // push it
        let mut builder = self.client
            .post(bulk_url);
        builder = self.auth_info.apply_to_builder(builder);
        let response_res = builder
            .header("Content-Type", "application/x-ndjson")
            .body(body_bytes)
            .send().await;
        match response_res {
            Ok(resp) => {
                let status = resp.status();
                let err_res = resp.error_for_status_ref()
                    .map(drop)
                    .map_err(Error::HttpClient);
                if let Ok(value) = resp.text().await {
                    debug!("Elastic response: [{}] {}", status, value);
                }
                err_res
            },
            Err(e) => Err(Error::HttpClient(e))
        }
    }

    #[instrument(skip(self))]
    pub async fn delete_document(&self, index: &str, id: &str) -> Result<(), Error> {
        let mut delete_url = self.base_url.clone();
        let mut delete_path_segs = delete_url.path_segments_mut()
            .expect("base URL does not have path segments");
        delete_path_segs.push(index);
        delete_path_segs.push("_doc");
        delete_path_segs.push(id);
        drop(delete_path_segs);

        let mut builder = self.client
            .delete(delete_url);
        builder = self.auth_info.apply_to_builder(builder);
        let response_res = builder
            .send().await;
        match response_res {
            Ok(resp) => {
                let status = resp.status();
                if let Ok(value) = resp.text().await {
                    debug!("Elastic response: [{}] {}", status, value);
                }
                Ok(())
            },
            Err(e) => Err(Error::HttpClient(e))
        }
    }

    #[instrument(skip(self))]
    pub async fn delete_all_documents(&self, index: &str) -> Result<(), Error> {
        let mut delete_url = self.base_url.clone();
        let mut delete_path_segs = delete_url.path_segments_mut()
            .expect("base URL does not have path segments");
        delete_path_segs.push(index);
        delete_path_segs.push("_delete_by_query");
        drop(delete_path_segs);

        let mut builder = self.client
            .delete(delete_url);
        builder = self.auth_info.apply_to_builder(builder);
        let response_res = builder
            .header("Content-Type", "application/json")
            .body("{\"query\":{\"match_all\":{}}}")
            .send().await;
        match response_res {
            Ok(resp) => {
                let status = resp.status();
                if let Ok(value) = resp.text().await {
                    debug!("Elastic response: [{}] {}", status, value);
                }
                Ok(())
            },
            Err(e) => Err(Error::HttpClient(e))
        }
    }

    #[instrument(skip(self))]
    pub async fn get_all_document_ids(&self, index: &str, sort_field: &str) -> Result<Vec<String>, Error> {
        let mut search_url = self.base_url.clone();
        let mut search_path_segs = search_url.path_segments_mut()
            .expect("base URL does not have path segments");
        search_path_segs.push(index);
        search_path_segs.push("_search");
        drop(search_path_segs);

        let mut search_after = serde_json::Value::Null;
        let mut ids = Vec::new();
        loop {
            debug!("searching after ID {:?}", search_after);
            let mut base_query_body = serde_json::json!({
                "query": {
                    "match_all": {},
                },
                "sort": [
                    {"_id": "asc"},
                ],
            });
            if !search_after.is_null() {
                base_query_body["search_after"] = search_after.clone();
            }
            let base_query_body_string = serde_json::to_string(&base_query_body)
                .expect("failed to serialize serde_json::Value to JSON?!");

            let mut builder = self.client
                .post(search_url.clone());
            builder = self.auth_info.apply_to_builder(builder);
            let response = builder
                .header("Content-Type", "application/json")
                .body(base_query_body_string)
                .send().await?;
            response.error_for_status_ref()?;
            let results_string = response.text().await?;
            let results_json: SearchResponse = serde_json::from_str(&results_string)?;
            if results_json.hits.hits.len() == 0 {
                break;
            }
            for result in results_json.hits.hits {
                ids.push(result.id);
                search_after = result.sort_key;
            }
        }
        Ok(ids)
    }
}
