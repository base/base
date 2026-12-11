//! HTTP client for the docs site.

use std::time::Duration;

use reqwest::{
    Response, StatusCode,
    header::{ACCEPT, CONTENT_TYPE},
};
use serde_json::json;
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
    /// The MCP tool that searches the docs.
    pub const SEARCH_TOOL: &str = "search_base_documentation";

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
    /// from `llms.txt`, fetched alongside the search; if that fails, hits keep the titles the
    /// search returned.
    pub async fn search(&self, query: &str) -> Result<SearchResults, DocsError> {
        let url = self.endpoint("mcp")?;
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": Self::SEARCH_TOOL, "arguments": { "query": query } },
        });
        let builder = self
            .http
            .post(url.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(request.to_string());
        let search = async { Self::body(&url, self.send(&url, builder).await?).await };
        let (body, llms_txt) = tokio::join!(search, self.llms_txt());
        let titles = llms_txt
            .map_or_else(|_| PageTitles::default(), |text| PageTitles::parse(&text, &self.base));
        SearchResults::from_mcp_body(query, &body?, &self.base, &titles)
            .map_err(|reason| DocsError::Protocol { url: url.to_string(), reason })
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
        let status = response.status();
        if !status.is_success() {
            return Err(DocsError::Status { url: url.to_string(), status });
        }
        response.text().await.map_err(|source| DocsError::Request { url: url.to_string(), source })
    }
}

#[cfg(test)]
mod tests {
    use httpmock::prelude::*;

    use super::*;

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

    #[tokio::test]
    async fn searches_through_mcp() {
        let server = MockServer::start_async().await;
        let mock = server
            .mock_async(|when, then| {
                when.method(POST).path("/mcp").body_includes("\"name\":\"search_base_documentation\"").body_includes("\"query\":\"gas\"");
                then.status(200).header("content-type", "text/event-stream").body(
                    "event: message\ndata: {\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"Title: Gas\\nLink: https://docs.base.org/fees#gas\\nPage: fees\\nContent: Gas costs depend on demand.\"}]},\"jsonrpc\":\"2.0\",\"id\":1}\n\n",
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

    #[tokio::test]
    async fn keeps_search_titles_when_llms_txt_fails() {
        let server = MockServer::start_async().await;
        server
            .mock_async(|when, then| {
                when.method(POST).path("/mcp");
                then.status(200).body(
                    "{\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"Title: Gas\\nLink: https://docs.base.org/fees#gas\\nPage: fees\\nContent: Gas costs depend on demand.\"}]},\"jsonrpc\":\"2.0\",\"id\":1}",
                );
            })
            .await;
        server
            .mock_async(|when, then| {
                when.path("/llms.txt");
                then.status(503);
            })
            .await;

        let results = client(&server).search("gas").await.unwrap();

        assert_eq!(results.results[0].title, "Gas");
        assert_eq!(results.results[0].section, None);
    }

    #[tokio::test]
    async fn fails_when_offline() {
        let client = DocsClient::new(Url::parse("http://127.0.0.1:9/").unwrap()).unwrap();

        assert!(matches!(client.search("gas").await, Err(DocsError::Request { .. })));
    }
}
