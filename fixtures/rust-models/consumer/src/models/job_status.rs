/// Generated from schema `internal/jobspec.JobStatus`.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, ::serde::Serialize, ::serde::Deserialize,
)]
#[serde(from = "String")]
pub enum JobStatus {
    #[serde(rename = "IN_PROGRESS")]
    InProgress,
    #[serde(rename = "done")]
    Done,
    #[serde(rename = "in-progress")]
    InProgress2,
    #[serde(rename = "queued")]
    Queued,
    /// An unrecognized wire value, preserved verbatim.
    #[serde(untagged)]
    Unknown(String),
}

impl ::core::convert::From<String> for JobStatus {
    fn from(wire: String) -> Self {
        match wire.as_str() {
            "IN_PROGRESS" => Self::InProgress,
            "done" => Self::Done,
            "in-progress" => Self::InProgress2,
            "queued" => Self::Queued,
            _ => Self::Unknown(wire),
        }
    }
}
