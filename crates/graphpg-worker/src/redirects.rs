//! Redirects: a request has secrets and data for one server, so it does not go on to another.

use reqwest::header::{HeaderMap, LOCATION};
use reqwest::{redirect, Client, StatusCode, Url};

/// Which redirects a client follows.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Follow {
    /// On the same server.
    SameServer,
    /// On the same server, and only those that send the request again as it is (307 and 308):
    /// after the others, a `POST` goes on as a `GET` without its body.
    SameServerAndRequest,
    /// To any server, for requests without anything secret.
    Anywhere,
}

const MAX: usize = 10;

pub(crate) fn client(follow: Follow) -> Client {
    let policy = redirect::Policy::custom(move |attempt| {
        let before = attempt.previous();
        let again = matches!(attempt.status().as_u16(), 307 | 308);
        let allowed = match follow {
            Follow::Anywhere => true,
            Follow::SameServer => same_server(&before[0], attempt.url()),
            Follow::SameServerAndRequest => again && same_server(&before[0], attempt.url()),
        };
        if before.len() > MAX {
            attempt.error("too many redirects")
        } else if allowed {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    Client::builder()
        .user_agent(concat!("graphpg-worker/", env!("CARGO_PKG_VERSION")))
        .redirect(policy)
        // An address can be a secret by itself
        .referer(false)
        .build()
        .expect("reqwest HTTP client")
}

/// Whether `to` is the server of `from`, or the same host with encryption.
fn same_server(from: &Url, to: &Url) -> bool {
    let encrypted = from.scheme() == "http"
        && to.scheme() == "https"
        && from.host() == to.host()
        && from.port_or_known_default() == Some(80)
        && to.port_or_known_default() == Some(443);
    from.origin() == to.origin() || encrypted
}

/// Where an answer that was not followed leads, without what may be secret in the address.
pub(crate) fn target(status: StatusCode, url: &Url, headers: &HeaderMap) -> Option<String> {
    if !status.is_redirection() {
        return None;
    }
    let mut to = url.join(headers.get(LOCATION)?.to_str().ok()?).ok()?;
    to.set_query(None);
    to.set_fragment(None);
    let _ = to.set_username("");
    let _ = to.set_password(None);
    Some(to.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_server() {
        for (from, to, same) in [
            ("http://a.com/x", "http://a.com/y", true),
            ("http://a.com/x", "https://a.com/x", true),
            ("https://a.com/x", "http://a.com/x", false),
            ("https://a.com/x", "https://b.a.com/x", false),
            ("http://a.com:8080/x", "http://a.com:9090/x", false),
            ("http://a.com:8080/x", "https://a.com/x", false),
        ] {
            let (from, to) = (Url::parse(from).unwrap(), Url::parse(to).unwrap());
            assert_eq!(same_server(&from, &to), same, "{from} to {to}");
        }
    }

    #[test]
    fn the_new_address_has_no_secrets() {
        let url = Url::parse("https://a.com/x").unwrap();
        let headers =
            HeaderMap::from_iter([(LOCATION, "//u:p@b.com/new?token=s#t".parse().unwrap())]);
        let to = target(StatusCode::FOUND, &url, &headers);
        assert_eq!(to.as_deref(), Some("https://b.com/new"));
        assert_eq!(target(StatusCode::OK, &url, &headers), None);
    }
}
