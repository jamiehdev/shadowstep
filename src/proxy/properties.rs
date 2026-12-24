//! property tests for the fields that cross the proxy in each direction.

use super::*;
use crate::config::Config;
use actix_web::test::TestRequest;
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::select;
use std::sync::LazyLock;

/// the hop-by-hop fields of RFC 9110 sections 7.6.1 and 11.7, and `Trailer`.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "proxy-authenticate",
    "proxy-authorization",
];

/// end-to-end fields, which a `Connection` field may still list.
const END_TO_END: [&str; 6] = [
    "age",
    "cache-control",
    "content-type",
    "etag",
    "set-cookie",
    "x-custom",
];

/// fields that the proxy writes itself on a response.
const REWRITTEN: [&str; 2] = ["content-length", CACHE_STATUS];

const ORIGIN_HOST: &str = "origin.internal:8081";
const CLIENT: &str = "192.0.2.7";

/// the request headers through which a client can claim another address,
/// host, scheme or path, listed here apart from the lists the proxy uses.
const CLIENT_CLAIMS: [&str; 15] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-forwarded-port",
    "x-forwarded-server",
    "x-forwarded-prefix",
    "x-forwarded-uri",
    "x-host",
    "x-forwarded-scheme",
    "x-original-host",
    "front-end-https",
    "x-real-ip",
    "x-original-url",
    "x-rewrite-url",
];

/// state for `upstream_request`, which reads only the origin URL, so the
/// asset directory need not outlive `build_state`.
static STATE: LazyLock<web::Data<AppState>> = LazyLock::new(|| {
    let assets = tempfile::tempdir().unwrap();
    let config = Config {
        origin_url: format!("http://{ORIGIN_HOST}/base/"),
        listen_addr: "127.0.0.1:0".to_owned(),
        asset_path: assets.path().to_owned(),
        cache_ttl_seconds: 300,
        cache_size_mb: 1,
        tls_cert_path: None,
        tls_key_path: None,
        tls_listen_addr: "127.0.0.1:0".to_owned(),
        upstream_timeout_seconds: 30,
        metrics_addr: None,
    };
    crate::build_state(&config).unwrap()
});

fn any_case(names: Vec<&'static str>) -> impl Strategy<Value = String> {
    (select(names), any::<bool>()).prop_map(|(name, upper)| {
        if upper {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        }
    })
}

/// a field of an origin response, by any of the names above.
fn response_field() -> impl Strategy<Value = (String, String)> {
    let names = [&HOP_BY_HOP[1..], &END_TO_END[..], &REWRITTEN[..]].concat();
    (any_case(names), "[a-z0-9]{1,4}")
}

/// a `Connection` field value that lists end-to-end field names.
fn connection_value() -> impl Strategy<Value = String> {
    let listed = [&END_TO_END[..], &["close", "x-absent"][..]].concat();
    vec((any_case(listed), "[ \t]{0,2}"), 0..3).prop_map(|options| {
        options
            .iter()
            .map(|(name, space)| format!("{space}{name}{space}"))
            .collect::<Vec<_>>()
            .join(",")
    })
}

fn head(fields: &[(String, String)]) -> Head {
    let fields: Fields = fields
        .iter()
        .map(|(name, value)| {
            (
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            )
        })
        .collect();
    let mut map = HeaderMap::new();
    for (name, value) in &fields {
        map.append(name.clone(), value.clone());
    }
    Head {
        status: StatusCode::OK,
        fields,
        map,
    }
}

/// the lowercased names that the `Connection` values list.
fn listed(connection: &[String]) -> Vec<String> {
    connection
        .iter()
        .flat_map(|value| value.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect()
}

fn pairs(fields: &Fields) -> Vec<(String, String)> {
    fields
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect()
}

fn sent_values(request: &hyper::http::request::Builder, name: &str) -> Vec<String> {
    request
        .headers_ref()
        .unwrap()
        .get_all(name)
        .iter()
        .map(|value| value.to_str().unwrap().to_owned())
        .collect()
}

proptest! {
    #[test]
    fn a_response_keeps_exactly_its_end_to_end_fields(
        fields in vec(response_field(), 0..12),
        connection in vec(connection_value(), 0..3),
        connection_first in any::<bool>(),
    ) {
        let connection_fields = connection.iter().map(|value| ("connection".to_owned(), value.clone()));
        let received: Vec<(String, String)> = if connection_first {
            connection_fields.chain(fields.iter().cloned()).collect()
        } else {
            fields.iter().cloned().chain(connection_fields).collect()
        };
        let head = head(&received);

        let forwarded = forwardable_fields(&head);

        let listed = listed(&connection);
        let end_to_end: Vec<(String, String)> = fields
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .filter(|(name, _)| {
                !HOP_BY_HOP.contains(&name.as_str())
                    && !REWRITTEN.contains(&name.as_str())
                    && !listed.contains(name)
            })
            .collect();
        prop_assert_eq!(pairs(&forwarded), end_to_end.clone());
        let without_age: Vec<_> = end_to_end.into_iter().filter(|(name, _)| name != "age").collect();
        prop_assert_eq!(pairs(&stored_fields(forwarded)), without_age);
    }

    #[test]
    fn the_origin_request_carries_only_the_proxys_forwarding_fields(
        claims in vec((any_case(CLIENT_CLAIMS.to_vec()), "[a-z0-9.]{1,12}"), 0..8),
        host in "[a-z]{1,8}\\.example(:8443)?",
        path in "/[a-z]{0,6}(\\?q=[a-z]{0,3})?",
    ) {
        let peer = format!("{CLIENT}:50000").parse().unwrap();
        let mut request = TestRequest::get()
            .uri(&path)
            .insert_header(("host", host.clone()))
            .insert_header(("accept", "text/html"))
            .peer_addr(peer);
        for (name, value) in &claims {
            request = request.append_header((name.clone(), value.clone()));
        }
        let request = request.to_http_request();
        let client = ClientInfo::from_request(&request);

        let (sent, target) = upstream_request(&request, &STATE, &client, &path).unwrap();

        prop_assert_eq!(target.to_string(), format!("http://{ORIGIN_HOST}/base{path}"));
        prop_assert_eq!(sent_values(&sent, "host"), [ORIGIN_HOST]);
        prop_assert_eq!(sent_values(&sent, "accept"), ["text/html"]);
        for name in CLIENT_CLAIMS {
            let expected = match name {
                "x-forwarded-for" => vec![CLIENT.to_owned()],
                "x-forwarded-proto" => vec!["http".to_owned()],
                "x-forwarded-host" => vec![host.clone()],
                _ => Vec::new(),
            };
            prop_assert_eq!(sent_values(&sent, name), expected, "{}", name);
        }
    }

    #[test]
    fn a_request_field_listed_in_connection_stays_on_the_client_hop(
        connection in vec(connection_value(), 1..3),
        fields in vec((any_case(END_TO_END.to_vec()), "[a-z0-9]{1,4}"), 0..6),
    ) {
        let mut request = TestRequest::get().uri("/page").insert_header(("host", "site.example"));
        for value in &connection {
            request = request.append_header(("connection", value.clone()));
        }
        for (name, value) in &fields {
            request = request.append_header((name.clone(), value.clone()));
        }
        let request = request.to_http_request();
        let client = ClientInfo::from_request(&request);

        let (sent, _) = upstream_request(&request, &STATE, &client, "/page").unwrap();

        let listed = listed(&connection);
        for name in END_TO_END {
            let expected: Vec<String> = fields
                .iter()
                .filter(|(n, _)| n.eq_ignore_ascii_case(name) && !listed.iter().any(|l| l == name))
                .map(|(_, value)| value.clone())
                .collect();
            prop_assert_eq!(sent_values(&sent, name), expected, "{}", name);
        }
        prop_assert!(sent_values(&sent, "connection").is_empty());
    }
}
