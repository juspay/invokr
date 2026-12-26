pub mod attempt;
pub mod config;
pub mod endpoint;
pub mod execution;
pub mod execution_log;
pub mod job;
pub mod organization;
pub mod payload_spec;
pub mod pg_cron_expr;
pub mod secret;
pub mod workspace;

pub use attempt::{Attempt, AttemptStatus};
pub use config::Config;
pub use endpoint::{Endpoint, EndpointType, RetryPolicy};
pub use execution::{Execution, ExecutionStatus};
pub use execution_log::ExecutionLog;
pub use job::{Job, JobStatus, TriggerType};
pub use organization::Organization;
pub use payload_spec::PayloadSpec;
pub use pg_cron_expr::PgCronExpr;
pub use secret::Secret;
pub use workspace::Workspace;

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{de::DeserializeOwned, Serialize};
    use std::fmt::{Debug, Display};
    use std::str::FromStr;

    /// The names are stored in the database and sent over the API, so the string
    /// form, the parsed form and the JSON form all have to agree.
    fn assert_names<T>(cases: &[(T, &str)])
    where
        T: Debug + Display + PartialEq + FromStr + Serialize + DeserializeOwned,
    {
        for (value, name) in cases {
            assert_eq!(value.to_string(), *name);
            assert_eq!(name.parse::<T>().ok().as_ref(), Some(value));
            assert_eq!(serde_json::to_value(value).unwrap(), *name);
            assert!(name.to_lowercase().parse::<T>().is_err());
        }
        assert!("".parse::<T>().is_err());
        assert!("UNKNOWN".parse::<T>().is_err());
    }

    #[test]
    fn enum_names_match_their_stored_strings() {
        assert_names(&[
            (TriggerType::IMMEDIATE, "IMMEDIATE"),
            (TriggerType::DELAYED, "DELAYED"),
            (TriggerType::CRON, "CRON"),
        ]);
        assert_names(&[
            (JobStatus::ACTIVE, "ACTIVE"),
            (JobStatus::RETIRED, "RETIRED"),
        ]);
        assert_names(&[
            (EndpointType::HTTP, "HTTP"),
            (EndpointType::KAFKA, "KAFKA"),
            (EndpointType::REDIS_STREAM, "REDIS_STREAM"),
            (EndpointType::INTERNAL, "INTERNAL"),
        ]);
        assert_names(&[
            (ExecutionStatus::PENDING, "PENDING"),
            (ExecutionStatus::QUEUED, "QUEUED"),
            (ExecutionStatus::RUNNING, "RUNNING"),
            (ExecutionStatus::RETRYING, "RETRYING"),
            (ExecutionStatus::SUCCESS, "SUCCESS"),
            (ExecutionStatus::FAILED, "FAILED"),
            (ExecutionStatus::CANCELLED, "CANCELLED"),
        ]);
        assert_names(&[
            (AttemptStatus::SUCCESS, "SUCCESS"),
            (AttemptStatus::FAILED, "FAILED"),
        ]);
    }
}
