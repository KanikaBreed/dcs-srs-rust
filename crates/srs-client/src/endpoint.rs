//! Endpoint syntax and bounded DNS resolution shared by desktop and console clients.
//! Hostnames must be ASCII: internationalized names must be entered in punycode
//! (`xn--…`) form, which the resolver then handles natively.
use std::{fmt, net::SocketAddr};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndpointError {
    Address,
    Resolve,
}
impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Address => "invalid endpoint address",
            Self::Resolve => "endpoint resolution failed",
        })
    }
}
impl std::error::Error for EndpointError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    host: String,
    port: u16,
    literal: Option<SocketAddr>,
}
impl Endpoint {
    pub fn parse(value: &str) -> Result<Self, EndpointError> {
        let value = value.trim();
        // Rust's integer parser accepts a leading `+`; endpoint ports are
        // decimal digits only, in both literal and hostname forms.
        if value
            .rsplit(':')
            .next()
            .is_some_and(|port| port.starts_with('+'))
        {
            return Err(EndpointError::Address);
        }
        if let Ok(address) = value.parse::<SocketAddr>() {
            if !permitted(address) {
                return Err(EndpointError::Address);
            }
            return Ok(Self {
                host: address.ip().to_string(),
                port: address.port(),
                literal: Some(address),
            });
        }
        let (host, port) = value.rsplit_once(':').ok_or(EndpointError::Address)?;
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(EndpointError::Address);
        }
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or(EndpointError::Address)?;
        if host.is_empty()
            || host.len() > 253
            || !host.is_ascii()
            || host.parse::<std::net::IpAddr>().is_ok()
            || host
                .strip_suffix('.')
                .unwrap_or(host)
                .split('.')
                .any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        {
            return Err(EndpointError::Address);
        }
        Ok(Self {
            host: host.to_ascii_lowercase(),
            port,
            literal: None,
        })
    }
    pub async fn resolve(&self) -> Result<Vec<SocketAddr>, EndpointError> {
        if let Some(address) = self.literal {
            return Ok(vec![address]);
        }
        let addresses = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tokio::net::lookup_host((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| EndpointError::Resolve)?
        .map_err(|_| EndpointError::Resolve)?;
        let mut result = Vec::new();
        for address in addresses.filter(|a| permitted(*a)).take(16) {
            if !result.contains(&address) {
                result.push(address);
            }
            if result.len() == 4 {
                break;
            }
        }
        if result.is_empty() {
            return Err(EndpointError::Resolve);
        }
        Ok(result)
    }
}
impl std::str::FromStr for Endpoint {
    type Err = EndpointError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}
fn permitted(address: SocketAddr) -> bool {
    address.port() != 0 && !address.ip().is_unspecified() && !address.ip().is_multicast()
}
impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(address) = self.literal {
            address.fmt(f)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn endpoints_require_explicit_port_and_bounded_dns_labels() {
        for value in [
            "localhost:5002",
            "srs.example.org:5002",
            "127.0.0.1:5002",
            "[::1]:5002",
        ] {
            assert!(Endpoint::parse(value).is_ok(), "{value}");
        }
        for value in [
            "https://srs.test:5002",
            "srs.test",
            "srs.test:0",
            "0.0.0.0:5002",
            "[::]:5002",
            "224.0.0.1:5002",
            "name:99999",
            "srs.test:+5002",
            "127.0.0.1:+5002",
            "bad name:5",
            "a..b:5",
            "-bad.test:5",
            "::1:5002",
            "bad/:5",
        ] {
            assert!(Endpoint::parse(value).is_err(), "{value}");
        }
        assert!(Endpoint::parse(&format!("{}.test:5002", "x".repeat(64))).is_err());
    }
    #[tokio::test]
    async fn localhost_resolution_is_bounded_without_public_network_access() {
        let addresses = Endpoint::parse("localhost:5002")
            .unwrap()
            .resolve()
            .await
            .unwrap();
        assert!(
            addresses.len() <= 4
                && addresses
                    .iter()
                    .all(|a| a.ip().is_loopback() && a.port() == 5002)
        );
    }
}
