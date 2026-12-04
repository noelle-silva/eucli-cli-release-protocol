//! Error type shared by every `eucli-cli-release-protocol` module.

/// Crate-wide result alias.
pub type Result<T> = std::result::Result<T, CliReleaseError>;

/// All failures surfaced by the CLI release protocol tool.
#[derive(Debug, thiserror::Error)]
pub enum CliReleaseError {
    /// A domain value failed validation.
    #[error("{0}")]
    Validation(String),
    /// The portable configuration is missing or invalid.
    #[error("{0}")]
    Config(String),
    /// `eucli-cli.json` is missing or malformed.
    #[error("{0}")]
    Manifest(String),
    /// A CLI catalog document is malformed.
    #[error("{0}")]
    Catalog(String),
    /// Release bundle construction failed.
    #[error("{0}")]
    Package(String),
    /// Offline release bundle verification failed.
    #[error("{0}")]
    Verification(String),
    /// A delegated `eucli-run` / `eucli-release` subprocess failed.
    #[error("{0}")]
    Runner(String),
    /// The portable config cannot be placed next to the executable.
    #[error("无法确定可执行文件所在目录以定位便携配置")]
    ExeDirNotFound,
    /// A filesystem failure with human-readable operation context.
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
}

impl CliReleaseError {
    /// Wrap an I/O failure with the operation that produced it.
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            source,
        }
    }
}
