//! HTTP client for the docs site.

use std::time::Duration;

use eventsource_stream::{EventStreamError, Eventsource};
use futures::StreamExt;
use reqwest::{
    Response, StatusCode,
    header::{ACCEPT, CONTENT_TYPE},
};
use serde_json::{Value, json};
use url::Url;

use crate::{DocPath, DocsError, DocsIndex, Page, PageTitles, SearchResults};

/// Fetches pages, the site outline, and search results from the docs site.
///
/// Pages are read as markdown from `<path>.md`, the outline from `llms.txt`, and search
/// goes through the site's MCP server. Nothing is cached or bundled.
#[derive(Clone, Debug)]
pub struct DocsClient {
    http: reqwest::Client,
    base: Url,
}

impl DocsClient {
    /// The public docs site.
    pub const DEFAULT_URL: &str = "https://docs.base.org";
    /// Time allowed to open a connection.
    pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
    /// Time allowed for a whole request, including the body.
    pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
    /// Search waits at most this long for optional page titles.
    pub const TITLE_TIMEOUT: Duration = Duration::from_secs(2);
    /// The MCP tool that searches the docs.
    pub const SEARCH_TOOL: &str = "search_base_documentation";

    const SEARCH_REQUEST_ID: u32 = 1;

    /// Creates a client for the docs site at `base`.
    pub fn new(mut base: Url) -> Result<Self, DocsError> {
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Self::CONNECT_TIMEOUT)
            .timeout(Self::REQUEST_TIMEOUT)
            .user_agent(concat!("base-docs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|source| DocsError::Request { url: base.to_string(), source })?;
        Ok(Self { http, base })
    }

    /// Returns the docs site URL, ending in `/`.
    pub const fn base_url(&self) -> &Url {
        &self.base
    }

    /// Fetches a page as markdown.
    pub async fn page(&self, path: &DocPath) -> Result<Page, DocsError> {
        let url = path.markdown_url(&self.base);
        let response =
            self.send(&url, self.http.get(url.clone()).header(ACCEPT, "text/markdown")).await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Err(DocsError::NotFound { path: path.to_string() });
        }
        let body = Self::body(&url, response).await?;
        Ok(Page::new(path, &path.page_url(&self.base), &body))
    }

    /// Fetches the site outline from `llms.txt`.
    pub async fn index(&self) -> Result<DocsIndex, DocsError> {
        Ok(DocsIndex::parse(&self.llms_txt().await?))
    }

    /// Searches the docs with the MCP search tool.
    ///
    /// The server is stateless, so a single `tools/call` request is enough. Page titles come
    /// from `llms.txt`, fetched alongside the search with a shorter timeout; hits keep the
    /// titles the search returned if the index is unavailable or slow.
    pub async fn search(&self, query: &str) -> Result<SearchResults, DocsError> {
        let url = self.endpoint("mcp")?;
        let request = json!({
            "jsonrpc": "2.0",
            "id": Self::SEARCH_REQUEST_ID,
            "method": "tools/call",
            "params": { "name": Self::SEARCH_TOOL, "arguments": { "query": query } },
        });
        let builder = self
            .http
            .post(url.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(request.to_string());
        let protocol = |reason| DocsError::Protocol { url: url.to_string(), reason };
        let search = async {
            let response = self.send(&url, builder).await?;
            let message = Self::mcp_response(&url, response).await?;
            SearchResults::from_mcp_response(query, &message, &self.base).map_err(protocol)
        };
        let titles = async {
            Ok(tokio::time::timeout(Self::TITLE_TIMEOUT, self.llms_txt())
                .await
                .ok()
                .and_then(Result::ok))
        };
        let (mut results, llms_txt) = tokio::try_join!(search, titles)?;
        if let Some(text) = llms_txt {
            results.enrich_titles(&PageTitles::parse(&text, &self.base));
        }
        Ok(results)
    }

    async fn mcp_response(url: &Url, response: Response) -> Result<Value, DocsError> {
        let protocol = |reason| DocsError::Protocol { url: url.to_string(), reason };
        let parse = |data: &str| {
            serde_json::from_str::<Value>(data)
                .map_err(|error| protocol(format!("invalid JSON-RPC body: {error}")))
        };
        let matches_id = |message: &Value| {
            message.get("id").and_then(Value::as_u64) == Some(u64::from(Self::SEARCH_REQUEST_ID))
        };
        let is_sse = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"));
        if !is_sse {
            let message = parse(&Self::body(url, response).await?)?;
            return if matches_id(&message) {
                Ok(message)
            } else {
                Err(protocol("JSON-RPC response has the wrong request ID".to_owned()))
            };
        }
        Self::check_status(url, &response)?;
        let events = response.bytes_stream().eventsource();
        tokio::pin!(events);
        while let Some(event) = events.next().await {
            let event = event.map_err(|error| match error {
                EventStreamError::Transport(source) => {
                    DocsError::Request { url: url.to_string(), source }
                }
                _ => protocol(error.to_string()),
            })?;
            let message = parse(&event.data)?;
            // Notifications and server requests may arrive before this call's response.
            if matches_id(&message) && message.get("method").is_none() {
                return Ok(message);
            }
        }
        Err(protocol("event stream ended before the matching JSON-RPC response".to_owned()))
    }

    async fn llms_txt(&self) -> Result<String, DocsError> {
        let url = self.endpoint("llms.txt")?;
        let response = self.send(&url, self.http.get(url.clone())).await?;
        Self::body(&url, response).await
    }

    fn endpoint(&self, path: &str) -> Result<Url, DocsError> {
        self.base.join(path).map_err(|_| DocsError::Protocol {
            url: self.base.to_string(),
            reason: format!("cannot join {path:?} to the docs URL"),
        })
    }

    async fn send(
        &self,
        url: &Url,
        builder: reqwest::RequestBuilder,
    ) -> Result<Response, DocsError> {
        builder.send().await.map_err(|source| DocsError::Request { url: url.to_string(), source })
    }

    async fn body(url: &Url, response: Response) -> Result<String, DocsError> {
        Self::check_status(url, &response)?;
        response.text().await.map_err(|source| DocsError::Request { url: url.to_string(), source })
    }

    fn check_status(url: &Url, response: &Response) -> Result<(), DocsError> {
        let status = response.status();
        if !status.is_success() {
            return Err(DocsError::Status { url: url.to_string(), status });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use httpmock::prelude::*;
    use rstest::rstest;
    use tokio::{io::AsyncWriteExt, net::TcpListener, time::timeout};

    use super::*;

    const HIT: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"Title: Gas\nLink: https://docs.base.org/fees#gas\nPage: fees\nContent: Gas costs depend on demand."}]}}"#;

    fn client(server: &MockServer) -> DocsClient {
        DocsClient::new(Url::parse(&server.base_url()).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn fetches_pages_as_markdown() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/get-started/base.md");
                then.status(200)
                    .header("content-type", "text/markdown")
                    .body("> ## Agent Instructions\n\n# Base\n\nBody.\n");
            })
            .await;
        let client = client(&server);
        let path = DocPath::parse("/get-started/base", client.base_url()).unwrap();

        let page = client.page(&path).await.unwrap();

        assert_eq!(page.title, "Base");
        assert_eq!(page.markdown, "# Base\n\nBody.\n");
        assert_eq!(page.url, format!("{}/get-started/base", server.base_url()));
    }

    #[tokio::test]
    async fn reports_missing_pages_and_server_errors() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.path("/missing.md");
                then.status(404);
            })
            .await;
        server
            .mock_async(|when, then| {
                when.path("/llms.txt");
                then.status(503);
            })
            .await;
        let client = client(&server);
        let missing = DocPath::parse("/missing", client.base_url()).unwrap();

        assert!(matches!(client.page(&missing).await, Err(DocsError::NotFound { .. })));
        assert!(matches!(
            client.index().await,
            Err(DocsError::Status { status: StatusCode::SERVICE_UNAVAILABLE, .. })
        ));
    }

    #[rstest]
    #[case("")]
    #[case(
        ": keepalive\r\n\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\r\n\r\n"
    )]
    #[case(
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":{\"content\":[]}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"message\":\"not our error\"}}\n\n"
    )]
    #[tokio::test]
    async fn searches_through_mcp(#[case] preceding_events: &str) {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST)
                    .path("/mcp")
                    .body_includes("\"name\":\"search_base_documentation\"")
                    .body_includes("\"query\":\"gas\"");
                then.status(200).header("content-type", "text/event-stream; charset=utf-8").body(
                    format!(
                        "{preceding_events}event: message\r\ndata: {{\r\ndata: {}\r\n\r\n",
                        &HIT[1..]
                    ),
                );
            })
            .await;
        server
            .mock_async(|when, then| {
                when.method(GET).path("/llms.txt");
                then.status(200)
                    .body(format!("- [Network Fees]({}/fees): Fees.\n", server.base_url()));
            })
            .await;

        let results = client(&server).search("gas").await.unwrap();

        mock.assert_async().await;
        assert_eq!(results.results.len(), 1);
        assert_eq!(results.results[0].title, "Network Fees");
        assert_eq!(results.results[0].section.as_deref(), Some("Gas"));
        assert_eq!(results.results[0].path, "/fees");
        assert_eq!(results.results[0].snippet, "Gas costs depend on demand.");
    }

    #[rstest]
    #[case(503, Duration::ZERO)]
    #[case(200, Duration::from_secs(4))]
    #[tokio::test]
    async fn keeps_search_titles_when_enrichment_fails(
        #[case] status: u16,
        #[case] delay: Duration,
    ) {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(POST).path("/mcp");
                then.status(200).body(HIT);
            })
            .await;
        server
            .mock_async(|when, then| {
                when.path("/llms.txt");
                then.status(status)
                    .delay(delay)
                    .body(format!("- [Network Fees]({}/fees): Fees.\n", server.base_url()));
            })
            .await;

        let results =
            timeout(Duration::from_secs(3), client(&server).search("gas")).await.unwrap().unwrap();

        assert_eq!(results.results[0].title, "Gas");
        assert_eq!(results.results[0].section, None);
    }

    #[rstest]
    #[case(
        "application/json",
        r#"{"jsonrpc":"2.0","id":1,"error":{"message":"bad query"}}"#,
        "search failed: bad query"
    )]
    #[case("application/json", r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"index offline"}]}}"#, "search failed: index offline")]
    #[case(
        "application/json",
        r#"{"jsonrpc":"2.0","id":2,"result":{"content":[]}}"#,
        "wrong request ID"
    )]
    #[case(
        "text/event-stream",
        "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[]}}\n\n",
        "ended before the matching"
    )]
    #[case("text/html", "<html>", "invalid JSON-RPC body")]
    #[tokio::test]
    async fn search_errors_do_not_wait_for_enrichment(
        #[case] content_type: &str,
        #[case] body: &str,
        #[case] expected: &str,
    ) {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.path("/mcp");
                then.status(200).header("content-type", content_type).body(body);
            })
            .await;
        server
            .mock_async(|when, then| {
                when.path("/llms.txt");
                then.delay(Duration::from_secs(4)).status(200);
            })
            .await;

        let error = timeout(Duration::from_millis(1500), client(&server).search("gas"))
            .await
            .expect("search waited for optional titles")
            .unwrap_err();
        assert!(matches!(error, DocsError::Protocol { reason, .. } if reason.contains(expected)));
    }

    #[tokio::test]
    async fn reads_the_response_without_waiting_for_sse_to_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/mcp", listener.local_addr().unwrap())).unwrap();
        let serve = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 65536\r\n\r\ndata: {HIT}\n\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            std::future::pending::<()>().await;
        };
        let read = async {
            let response = reqwest::get(url.clone()).await.unwrap();
            DocsClient::mcp_response(&url, response).await.unwrap()
        };
        tokio::select! {
            () = serve => unreachable!("server holds the stream open"),
            response = timeout(Duration::from_secs(3), read) => {
                assert_eq!(response.unwrap(), serde_json::from_str::<Value>(HIT).unwrap());
            }
        }
    }

    #[tokio::test]
    async fn fails_when_offline() {
        let client = DocsClient::new(Url::parse("http://127.0.0.1:9/").unwrap()).unwrap();

        assert!(matches!(client.search("gas").await, Err(DocsError::Request { .. })));
    }
}
