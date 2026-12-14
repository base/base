#![doc = include_str!("../README.md")]
#![doc(issue_tracker_base_url = "https://github.com/base/base/issues/")]
#![cfg_attr(docsrs, feature(doc_cfg, doc_auto_cfg))]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod client;
pub use client::DocsClient;

mod command;
pub use command::{DocsAction, DocsCommand};

mod components;
pub use components::{ComponentTag, Components};

mod error;
pub use error::DocsError;

mod index;
pub use index::{DocsIndex, IndexSection, PageTitles};

mod output;
pub use output::{DisplayMode, OutputArgs, OutputFormat, Pager, Terminal};

mod page;
pub use page::Page;

mod path;
pub use path::DocPath;

mod render;
pub use render::{MarkdownRenderer, StyledText, Theme};

mod search;
pub use search::{SearchHit, SearchResults};
