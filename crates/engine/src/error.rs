use reqwest::StatusCode;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("server returned {0}")]
    Http(StatusCode),
    #[error("Not enough disk space: need {} MB, only {} MB free", .need >> 20, .free >> 20)]
    DiskFull { need: u64, free: u64 },
    #[error("server ignored the Range header")]
    RangeIgnored,
    #[error("server sent the wrong byte range")]
    WrongRange,
    #[error("file changed on the server")]
    FileChanged,
    #[error("server returned a web page instead of a file")]
    HtmlPage,
    #[error("link expired or server stopped supporting resume (partial data kept)")]
    NoResume,
    #[error("download link expired")]
    LinkExpired,
    #[error("connection closed early")]
    ClosedEarly,
    #[error("connection stalled")]
    Stalled,
    #[error("incomplete: got {got} of {total} bytes (run again to resume)")]
    Incomplete { got: u64, total: u64 },
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("disk error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    External(String),
}
