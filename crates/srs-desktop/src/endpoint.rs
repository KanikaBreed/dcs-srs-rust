#![forbid(unsafe_code)]
//! Desktop uses the shared endpoint parser and bounded resolver from `srs-client`.
use crate::session::Problem;
pub use srs_client::endpoint::Endpoint;

impl From<srs_client::endpoint::EndpointError> for Problem {
    fn from(error: srs_client::endpoint::EndpointError) -> Self {
        match error {
            srs_client::endpoint::EndpointError::Address => Problem::Address,
            srs_client::endpoint::EndpointError::Resolve => Problem::Resolve,
        }
    }
}
