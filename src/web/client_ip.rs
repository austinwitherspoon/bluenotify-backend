//! Finds out which client a request came from, for rate limiting.

use axum::extract::ConnectInfo;
use axum::http::Request;
use std::net::{IpAddr, SocketAddr};
use tower_governor::key_extractor::KeyExtractor;
use tower_governor::GovernorError;

/// Uses the address added to `X-Forwarded-For` by the outermost of our reverse proxies.
///
/// Each proxy adds the address it got the request from to the end of the list. Anything before
/// that was sent by the client, who can put any address there.
#[derive(Debug, Clone, Copy)]
pub struct ClientIpKeyExtractor {
    /// How many reverse proxies requests go through. If it's 0, headers are ignored.
    pub trusted_proxies: usize,
}

impl ClientIpKeyExtractor {
    fn from_headers<T>(&self, request: &Request<T>) -> Option<IpAddr> {
        if self.trusted_proxies == 0 {
            return None;
        }
        let forwarded_for = request
            .headers()
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .collect::<Vec<_>>();
        if forwarded_for.is_empty() {
            // Some proxies are only set up to send this one
            let real_ip = request.headers().get("x-real-ip")?;
            return real_ip.to_str().ok()?.trim().parse().ok();
        }
        let index = forwarded_for.len().checked_sub(self.trusted_proxies)?;
        let address = forwarded_for[index].trim();
        address
            .parse::<IpAddr>()
            .or_else(|_| address.parse::<SocketAddr>().map(|address| address.ip()))
            .ok()
    }
}

impl KeyExtractor for ClientIpKeyExtractor {
    type Key = IpAddr;

    fn extract<T>(&self, request: &Request<T>) -> Result<IpAddr, GovernorError> {
        self.from_headers(request)
            .or_else(|| {
                let peer = request.extensions().get::<ConnectInfo<SocketAddr>>()?;
                Some(peer.ip())
            })
            .ok_or(GovernorError::UnableToExtractKey)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extract(trusted_proxies: usize, headers: &[(&str, &str)]) -> String {
        let mut request = Request::builder();
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(()).unwrap();
        let peer = SocketAddr::from(([10, 0, 0, 1], 1234));
        request.extensions_mut().insert(ConnectInfo(peer));
        ClientIpKeyExtractor { trusted_proxies }
            .extract(&request)
            .unwrap()
            .to_string()
    }

    #[test]
    fn ignores_addresses_sent_by_the_client() {
        let forged = [("x-forwarded-for", "1.1.1.1, 2.2.2.2")];
        assert_eq!(extract(0, &forged), "10.0.0.1");
        assert_eq!(extract(1, &forged), "2.2.2.2");
        assert_eq!(extract(2, &forged), "1.1.1.1");
        // Not even one entry per proxy
        assert_eq!(extract(3, &forged), "10.0.0.1");

        let separate = [("x-forwarded-for", "1.1.1.1"), ("x-forwarded-for", "::2")];
        assert_eq!(extract(1, &separate), "::2");
        let real_ip = ("x-real-ip", "3.3.3.3");
        assert_eq!(extract(1, &[forged[0], real_ip]), "2.2.2.2");
        assert_eq!(extract(1, &[real_ip]), "3.3.3.3");
        assert_eq!(extract(0, &[real_ip]), "10.0.0.1");
        assert_eq!(extract(1, &[("x-forwarded-for", "4.4.4.4:80")]), "4.4.4.4");
        assert_eq!(extract(1, &[("x-forwarded-for", "nonsense")]), "10.0.0.1");
        assert_eq!(extract(1, &[]), "10.0.0.1");
    }
}
