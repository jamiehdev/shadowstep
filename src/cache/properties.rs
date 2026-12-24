//! property tests for the cache key, the storing rules and revalidation.

use super::*;
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::*;
use proptest::sample::{select, subsequence};

const STORE_TTL: Duration = Duration::from_secs(300);

/// the request fields that a generated `Vary` field may name.
const VARY_POOL: [&str; 4] = ["accept", "accept-encoding", "accept-language", "x-tenant"];

/// a request's value for each field in `VARY_POOL`, or `None` when the
/// request does not carry the field.
type Selecting = Vec<Option<String>>;

fn selecting() -> impl Strategy<Value = Selecting> {
    vec(option::of("[ab]{0,2}"), VARY_POOL.len())
}

fn selected<'a>(selecting: &'a Selecting, name: &str) -> &'a Option<String> {
    let index = VARY_POOL.iter().position(|n| *n == name).unwrap();
    &selecting[index]
}

fn header_map<N: AsRef<str>, V: AsRef<str>>(fields: &[(N, V)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in fields {
        map.append(
            HeaderName::from_bytes(name.as_ref().as_bytes()).unwrap(),
            HeaderValue::from_str(value.as_ref()).unwrap(),
        );
    }
    map
}

fn fields_of(fields: &[(&str, &str)]) -> Fields {
    fields
        .iter()
        .map(|(name, value)| {
            (
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            )
        })
        .collect()
}

fn request(selecting: &Selecting) -> HeaderMap {
    let fields: Vec<(&str, &str)> = VARY_POOL
        .iter()
        .zip(selecting)
        .filter_map(|(name, value)| Some((*name, value.as_deref()?)))
        .collect();
    header_map(&fields)
}

/// `Vary` field lines that name each of `names` once or twice, in any order
/// and case, on one line or two.
fn spelled(names: Vec<&'static str>) -> impl Strategy<Value = Vec<String>> {
    let count = names.len();
    (
        Just(names).prop_shuffle(),
        vec(any::<bool>(), count),
        vec(any::<bool>(), count),
        0..=count,
    )
        .prop_map(|(names, upper, twice, split)| {
            let mut tokens = Vec::new();
            for ((name, upper), twice) in names.iter().zip(upper).zip(twice) {
                let token = if upper {
                    name.to_ascii_uppercase()
                } else {
                    (*name).to_owned()
                };
                if twice {
                    tokens.push(token.clone());
                }
                tokens.push(token);
            }
            let split = split.min(tokens.len());
            [&tokens[..split], &tokens[split..]]
                .iter()
                .filter(|line| !line.is_empty())
                .map(|line| line.join(" , "))
                .collect()
        })
}

/// some of `VARY_POOL` and a `Vary` spelling of them.
fn vary_field() -> impl Strategy<Value = (Vec<&'static str>, Vec<String>)> {
    subsequence(VARY_POOL.to_vec(), 0..=VARY_POOL.len())
        .prop_flat_map(|names| (Just(names.clone()), spelled(names)))
}

/// a cacheable response with the `Vary` field `lines`.
fn varying(lines: &[String]) -> HeaderMap {
    let mut fields = vec![("cache-control", "max-age=60")];
    fields.extend(lines.iter().map(|line| ("vary", line.as_str())));
    header_map(&fields)
}

fn store() -> Store {
    Store::new(16, STORE_TTL)
}

fn page() -> PrimaryKey {
    PrimaryKey::new("https", "site.example", "/page")
}

/// stores `body` as the origin's `response` to the GET `request`.
fn insert(
    store: &Store,
    primary: &PrimaryKey,
    request: &HeaderMap,
    response: &HeaderMap,
    stored: Fields,
    body: &'static str,
) -> bool {
    let policy = RequestPolicy::new(&Method::GET, request);
    let Some((keep, vary)) = storable(&policy, request, StatusCode::OK, response) else {
        return false;
    };
    store
        .insert_response(
            primary.clone(),
            vary,
            &keep,
            StatusCode::OK,
            stored,
            Bytes::from_static(body.as_bytes()),
        )
        .is_some()
}

/// the body of the stored response that `request` selects, fresh or stale.
fn found(store: &Store, primary: &PrimaryKey, request: &HeaderMap) -> Option<Bytes> {
    match store.lookup(primary, request, None)? {
        Lookup::Fresh(response) => Some(response.body.clone()),
        Lookup::Stale(entry) => Some(entry.response.body.clone()),
    }
}

/// one Cache-Control directive of a generated response.
#[derive(Clone, Debug)]
enum Directive {
    Public,
    Private,
    QualifiedPrivate,
    NoStore,
    NoCache,
    QualifiedNoCache,
    MaxAge(u64),
    SMaxAge(u64),
    MustRevalidate,
    Extension,
    /// an extension whose quoted argument holds a comma and "private"
    QuotedDecoy,
}

impl Directive {
    fn text(&self) -> String {
        match self {
            Directive::Public => "public".to_owned(),
            Directive::Private => "private".to_owned(),
            Directive::QualifiedPrivate => "private=\"set-cookie\"".to_owned(),
            Directive::NoStore => "no-store".to_owned(),
            Directive::NoCache => "no-cache".to_owned(),
            Directive::QualifiedNoCache => "no-cache=\"set-cookie, x-user\"".to_owned(),
            Directive::MaxAge(seconds) => format!("max-age={seconds}"),
            Directive::SMaxAge(seconds) => format!("s-maxage={seconds}"),
            Directive::MustRevalidate => "must-revalidate".to_owned(),
            Directive::Extension => "immutable".to_owned(),
            Directive::QuotedDecoy => "ext=\"a, private, no-store\"".to_owned(),
        }
    }

    fn forbids_storing(&self) -> bool {
        matches!(
            self,
            Directive::Private
                | Directive::QualifiedPrivate
                | Directive::NoStore
                | Directive::NoCache
                | Directive::QualifiedNoCache
        )
    }
}

fn directive() -> impl Strategy<Value = Directive> {
    prop_oneof![
        Just(Directive::Public),
        Just(Directive::Private),
        Just(Directive::QualifiedPrivate),
        Just(Directive::NoStore),
        Just(Directive::NoCache),
        Just(Directive::QualifiedNoCache),
        (0u64..120).prop_map(Directive::MaxAge),
        (0u64..120).prop_map(Directive::SMaxAge),
        Just(Directive::MustRevalidate),
        Just(Directive::Extension),
        Just(Directive::QuotedDecoy),
    ]
}

/// a Cache-Control field as an origin might spell it.
#[derive(Clone, Debug)]
struct CacheControl {
    directives: Vec<Directive>,
    /// the field lines that carry the directives
    lines: Vec<String>,
}

impl CacheControl {
    fn has_public(&self) -> bool {
        self.directives
            .iter()
            .any(|d| matches!(d, Directive::Public))
    }

    fn forbids_storing(&self) -> bool {
        self.directives.iter().any(Directive::forbids_storing)
    }

    /// the first s-maxage, or else the first max-age.
    fn lifetime(&self) -> Option<u64> {
        let shared = self.directives.iter().find_map(|d| match d {
            Directive::SMaxAge(seconds) => Some(*seconds),
            _ => None,
        });
        let any = self.directives.iter().find_map(|d| match d {
            Directive::MaxAge(seconds) => Some(*seconds),
            _ => None,
        });
        shared.or(any)
    }

    fn fields(&self) -> Vec<(&'static str, &str)> {
        self.lines
            .iter()
            .map(|line| ("cache-control", line.as_str()))
            .collect()
    }
}

/// directives in any case, with optional space around them, on one field
/// line or two.
fn cache_control(most: usize) -> impl Strategy<Value = CacheControl> {
    let spelled = (directive(), any::<bool>(), "[ \t]{0,2}", "[ \t]{0,2}");
    (vec(spelled, 0..=most), 0..=most).prop_map(|(spelled, split)| {
        let texts: Vec<String> = spelled
            .iter()
            .map(|(directive, upper, before, after)| {
                let text = directive.text();
                let text = if *upper {
                    text.to_ascii_uppercase()
                } else {
                    text
                };
                format!("{before}{text}{after}")
            })
            .collect();
        let split = split.min(texts.len());
        let lines = [&texts[..split], &texts[split..]]
            .iter()
            .filter(|line| !line.is_empty())
            .map(|line| line.join(","))
            .collect();
        let directives = spelled.into_iter().map(|(d, ..)| d).collect();
        CacheControl { directives, lines }
    })
}

#[derive(Clone, Copy, Debug)]
struct Status {
    code: u16,
    /// cacheable by default (RFC 9110 section 15.1) and not partial
    cacheable: bool,
}

fn status() -> impl Strategy<Value = Status> {
    let cacheable = select(vec![200, 203, 204, 301, 404]).prop_map(|code| Status {
        code,
        cacheable: true,
    });
    let uncacheable = select(vec![206, 302, 304, 500, 503]).prop_map(|code| Status {
        code,
        cacheable: false,
    });
    prop_oneof![2 => cacheable, 1 => uncacheable]
}

#[derive(Clone, Debug)]
enum VaryField {
    Absent,
    Names,
    Star,
}

#[derive(Clone, Debug)]
struct Exchange {
    method: Method,
    request_no_store: bool,
    authorization: bool,
    cookie: bool,
    method_override: Option<&'static str>,
    status: Status,
    cache_control: CacheControl,
    set_cookie: bool,
    vary: VaryField,
    age: Option<u64>,
    /// seconds from `Date` to `Expires`, when the response has both
    expires_in: Option<i64>,
}

impl Exchange {
    fn request(&self) -> HeaderMap {
        let mut fields = Vec::new();
        if self.request_no_store {
            fields.push(("cache-control", "no-store"));
        }
        if self.authorization {
            fields.push(("authorization", "Bearer token"));
        }
        if self.cookie {
            fields.push(("cookie", "session=1"));
        }
        if let Some(name) = self.method_override {
            fields.push((name, "DELETE"));
        }
        header_map(&fields)
    }

    fn response(&self) -> HeaderMap {
        let date = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut fields: Vec<(&str, String)> = self
            .cache_control
            .fields()
            .into_iter()
            .map(|(name, value)| (name, value.to_owned()))
            .collect();
        if self.set_cookie {
            fields.push(("set-cookie", "session=1".to_owned()));
        }
        match self.vary {
            VaryField::Absent => {}
            VaryField::Names => fields.push(("vary", "accept-encoding".to_owned())),
            VaryField::Star => fields.push(("vary", "accept-encoding, *".to_owned())),
        }
        if let Some(age) = self.age {
            fields.push(("age", age.to_string()));
        }
        if let Some(expires_in) = self.expires_in {
            let offset = Duration::from_secs(expires_in.unsigned_abs());
            let expires = if expires_in < 0 {
                date - offset
            } else {
                date + offset
            };
            fields.push(("date", httpdate::fmt_http_date(date)));
            fields.push(("expires", httpdate::fmt_http_date(expires)));
        }
        header_map(&fields)
    }

    /// whether RFC 9111 section 3 and this cache's stricter rules let a
    /// shared cache store the response.
    fn may_be_stored(&self) -> bool {
        let lifetime = self
            .cache_control
            .lifetime()
            .or(self.expires_in.map(|seconds| seconds.max(0).unsigned_abs()));
        let fresh = lifetime.is_some_and(|lifetime| lifetime > self.age.unwrap_or(0));
        let has_credentials = self.authorization || self.cookie;
        self.method == Method::GET
            && !self.request_no_store
            && self.method_override.is_none()
            && self.status.cacheable
            && !self.set_cookie
            && !self.cache_control.forbids_storing()
            && (!has_credentials || self.cache_control.has_public())
            && !matches!(self.vary, VaryField::Star)
            && fresh
    }
}

fn exchange() -> impl Strategy<Value = Exchange> {
    let request = (
        select(vec![Method::GET, Method::GET, Method::HEAD, Method::POST]),
        proptest::bool::weighted(0.1),
        proptest::bool::weighted(0.2),
        proptest::bool::weighted(0.2),
        option::weighted(
            0.1,
            select(vec![
                "x-http-method-override",
                "X-HTTP-Method",
                "x-method-override",
            ]),
        ),
    );
    let response = (
        status(),
        cache_control(5),
        proptest::bool::weighted(0.1),
        select(vec![
            VaryField::Absent,
            VaryField::Absent,
            VaryField::Names,
            VaryField::Star,
        ]),
        option::of(0u64..120),
        option::of(-120i64..120),
    );
    (request, response).prop_map(
        |(
            (method, request_no_store, authorization, cookie, method_override),
            (status, cache_control, set_cookie, vary, age, expires_in),
        )| Exchange {
            method,
            request_no_store,
            authorization,
            cookie,
            method_override,
            status,
            cache_control,
            set_cookie,
            vary,
            age,
            expires_in,
        },
    )
}

/// any bytes that form a field value: no control characters but tab.
fn field_value() -> impl Strategy<Value = HeaderValue> {
    let byte = prop_oneof![
        4 => select(b",\"\\= \t".to_vec()),
        4 => 0x21u8..0x7f,
        1 => 0x80u8..=0xff,
    ];
    vec(byte, 0..48).prop_map(|bytes| HeaderValue::from_bytes(&bytes).unwrap())
}

/// the stale handle of the response that `request` selects.
fn stale_entry(store: &Store, primary: &PrimaryKey, request: &HeaderMap) -> StaleEntry {
    // every response in these tests is stored with an Age of a second or
    // more, so none is as young as a request max-age of 0 asks
    match store.lookup(primary, request, Some(Duration::ZERO)) {
        Some(Lookup::Stale(entry)) => entry,
        _ => panic!("no stored response to revalidate"),
    }
}

const TAGGED: [(&str, &str); 2] = [("cache-control", "public, max-age=60"), ("etag", "\"v1\"")];

/// stores `body` under `page()` as a tagged public response that is a
/// second old.
fn insert_tagged(store: &Store, body: &'static str) {
    let mut response = TAGGED.to_vec();
    response.push(("age", "1"));
    let stored = insert(
        store,
        &page(),
        &HeaderMap::new(),
        &header_map(&response),
        fields_of(&TAGGED),
        body,
    );
    assert!(stored);
}

/// the fields of a 304 with `cache_control`, and a `Set-Cookie` if asked.
fn not_modified(cache_control: &CacheControl, set_cookie: bool) -> Fields {
    let mut update = fields_of(&cache_control.fields());
    if set_cookie {
        update.extend(fields_of(&[("set-cookie", "session=1")]));
    }
    update
}

fn values<'a>(fields: &'a Fields, name: &str) -> Vec<&'a HeaderValue> {
    fields
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, value)| value)
        .collect()
}

/// a response that was stored `elapsed` ago, give or take half a `UNIT`.
fn stored_response(elapsed: Duration, ttl: Duration, stale: StaleRules) -> Option<StoredResponse> {
    Some(StoredResponse {
        status: StatusCode::OK,
        headers: Fields::new(),
        body: Bytes::new(),
        stored_at: Instant::now().checked_sub(elapsed + UNIT / 2)?,
        initial_age: Duration::ZERO,
        ttl,
        grace: Duration::ZERO,
        stale,
    })
}

/// the step between generated times. the test reads the clock up to half a
/// step after it builds a response.
const UNIT: Duration = Duration::from_secs(2);

fn swap_case(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect()
}

/// a part of a URI that matches `pattern`, and a second that is the same,
/// differs only in the case of its letters, or is drawn afresh.
fn related(pattern: &'static str) -> impl Strategy<Value = (String, String)> {
    pattern.prop_flat_map(move |first| {
        let second = prop_oneof![
            2 => Just(first.clone()),
            2 => Just(swap_case(&first)),
            1 => pattern,
        ];
        (Just(first), second)
    })
}

proptest! {
    #[test]
    fn primary_key_ignores_case_in_scheme_and_host_only(
        (scheme_1, scheme_2) in related("(http|HTTP|https|Https)"),
        (host_1, host_2) in related("[aAb]\\.(example|EXAMPLE)(:8080)?"),
        (path_1, path_2) in related("/[aAb]{0,2}(\\?[xX]=[12]?)?"),
    ) {
        let stored_under = PrimaryKey::new(&scheme_1, &host_1, &path_1);
        let asked_for = PrimaryKey::new(&scheme_2, &host_2, &path_2);
        let same = scheme_1.eq_ignore_ascii_case(&scheme_2)
            && host_1.eq_ignore_ascii_case(&host_2)
            && path_1 == path_2;
        let store = store();
        let request = HeaderMap::new();
        prop_assert!(insert(&store, &stored_under, &request, &varying(&[]), Fields::new(), "stored"));

        prop_assert_eq!(stored_under == asked_for, same);
        prop_assert_eq!(found(&store, &asked_for, &request).is_some(), same);
    }

    #[test]
    fn a_variant_answers_only_requests_with_its_vary_values(
        (names, lines) in vary_field(),
        stored_for in selecting(),
        asked_by in selecting(),
    ) {
        let store = store();
        prop_assert!(insert(&store, &page(), &request(&stored_for), &varying(&lines), Fields::new(), "stored"));

        let same_variant = names
            .iter()
            .all(|name| selected(&stored_for, name) == selected(&asked_by, name));
        prop_assert_eq!(found(&store, &page(), &request(&asked_by)).is_some(), same_variant);
    }

    #[test]
    fn a_response_with_other_vary_names_replaces_every_variant(
        (names_1, lines_1) in vary_field(),
        (names_2, lines_2) in vary_field(),
        first in selecting(),
        second in selecting(),
    ) {
        let store = store();
        prop_assert!(insert(&store, &page(), &request(&first), &varying(&lines_1), Fields::new(), "first"));
        prop_assert!(insert(&store, &page(), &request(&second), &varying(&lines_2), Fields::new(), "second"));

        let same_variant = names_2
            .iter()
            .all(|name| selected(&first, name) == selected(&second, name));
        let expected = if same_variant {
            Some("second")
        } else if names_1 == names_2 {
            Some("first")
        } else {
            None
        };
        prop_assert_eq!(found(&store, &page(), &request(&second)), Some(Bytes::from_static(b"second")));
        prop_assert_eq!(found(&store, &page(), &request(&first)), expected.map(|b| Bytes::from_static(b.as_bytes())));
    }

    #[test]
    fn invalidation_hides_every_variant(
        (_, lines) in vary_field(),
        stored_for in vec(selecting(), 1..4),
    ) {
        let store = store();
        for selecting in &stored_for {
            prop_assert!(insert(&store, &page(), &request(selecting), &varying(&lines), Fields::new(), "stored"));
        }

        store.invalidate(&page());

        for selecting in &stored_for {
            prop_assert!(found(&store, &page(), &request(selecting)).is_none());
        }
    }

    #[test]
    fn vary_with_a_star_member_is_never_stored(
        (_, lines) in vary_field(),
        star_line in 0usize..3,
        star_first in any::<bool>(),
    ) {
        let mut lines = lines;
        let star_line = star_line.min(lines.len());
        if star_line == lines.len() {
            lines.push("*".to_owned());
        } else if star_first {
            lines[star_line].insert_str(0, "* ,");
        } else {
            lines[star_line].push_str(", *");
        }
        let request = HeaderMap::new();
        let policy = RequestPolicy::new(&Method::GET, &request);

        prop_assert!(storable(&policy, &request, StatusCode::OK, &varying(&lines)).is_none());
    }

    #[test]
    fn a_response_is_stored_only_when_a_shared_cache_may_store_it(exchange in exchange()) {
        let request = exchange.request();
        let policy = RequestPolicy::new(&exchange.method, &request);
        let status = StatusCode::from_u16(exchange.status.code).unwrap();

        let stored = storable(&policy, &request, status, &exchange.response()).is_some();

        prop_assert_eq!(stored, exchange.may_be_stored());
    }

    #[test]
    fn a_stored_response_is_fresh_for_no_longer_than_the_origin_allows(
        cache_control in cache_control(4),
        age in 0u64..120,
    ) {
        let request = HeaderMap::new();
        let policy = RequestPolicy::new(&Method::GET, &request);
        let mut fields: Vec<(&str, String)> = cache_control
            .fields()
            .into_iter()
            .map(|(name, value)| (name, value.to_owned()))
            .collect();
        fields.push(("age", age.to_string()));

        if let Some((keep, _)) = storable(&policy, &request, StatusCode::OK, &header_map(&fields)) {
            let lifetime = cache_control.lifetime().unwrap();
            prop_assert_eq!(keep.ttl, Duration::from_secs(lifetime - age));
            prop_assert_eq!(keep.initial_age, Duration::from_secs(age));
        }
    }

    #[test]
    fn cache_control_splits_without_losing_a_byte(value in field_value()) {
        let directives = Directives::parse([&value]);

        prop_assert_eq!(directives.malformed, value.to_str().is_err());
        if let Ok(text) = value.to_str() {
            prop_assert_eq!(split_outside_quotes(text).join(","), text);
        }
    }

    #[test]
    fn a_cache_control_line_that_is_not_ascii_rules_out_the_cache(
        value in field_value().prop_filter("ASCII", |v| v.to_str().is_err()),
        malformed_first in any::<bool>(),
    ) {
        let good = HeaderValue::from_static("public, max-age=60");
        let mut map = HeaderMap::new();
        let (first, second) = if malformed_first { (value, good) } else { (good, value) };
        map.append(header::CACHE_CONTROL, first);
        map.append(header::CACHE_CONTROL, second);
        let plain = HeaderMap::new();

        let as_response = storable(&RequestPolicy::new(&Method::GET, &plain), &plain, StatusCode::OK, &map);
        let as_request = RequestPolicy::new(&Method::GET, &map);

        prop_assert!(as_response.is_none());
        prop_assert!(as_request.bypasses_cache());
    }

    #[test]
    fn only_digits_are_delta_seconds(argument in "[0-9]{0,24}|[ 0-9a-f+.-]{0,8}") {
        let value = HeaderValue::from_str(&format!("max-age={argument}")).unwrap();

        let seconds = Directives::parse([&value]).seconds("max-age");

        let digits = argument.trim();
        let expected = if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            Duration::from_secs(digits.parse().unwrap_or(u64::MAX))
        } else {
            Duration::ZERO
        };
        prop_assert_eq!(seconds, Some(expected));
    }

    #[test]
    fn request_policy_never_lets_an_unsafe_or_private_request_share(
        method in select(vec![Method::GET, Method::HEAD, Method::POST, Method::PUT, Method::DELETE]),
        directives in subsequence(vec!["no-store", "no-cache", "max-age=5", "No-Store", "only-if-cached"], 0..=3),
        credentials in option::of(select(vec!["authorization", "cookie"])),
        precondition in option::of(select(vec!["if-none-match", "if-modified-since", "if-match", "if-unmodified-since", "if-range"])),
        method_override in option::of(select(vec!["x-http-method-override", "X-Http-Method", "x-method-override"])),
    ) {
        let cache_control = directives.join(", ");
        let mut fields = Vec::new();
        if !directives.is_empty() {
            fields.push(("cache-control", cache_control.as_str()));
        }
        fields.extend(credentials.map(|name| (name, "secret")));
        fields.extend(precondition.map(|name| (name, "\"v1\"")));
        fields.extend(method_override.map(|name| (name, "DELETE")));
        let request = header_map(&fields);

        let policy = RequestPolicy::new(&method, &request);

        let no_store = directives.iter().any(|d| d.eq_ignore_ascii_case("no-store"));
        let no_cache = directives.contains(&"no-cache");
        let read = method == Method::GET || method == Method::HEAD;
        let usable = read && method_override.is_none() && !no_store;
        let may_serve = usable && !no_cache;
        let may_store = usable && method == Method::GET;
        prop_assert_eq!(policy.may_serve, may_serve);
        prop_assert_eq!(policy.bypasses_cache(), !may_serve && !may_store);
        let shares = policy.may_serve && credentials.is_none() && precondition.is_none();
        prop_assert_eq!(policy.may_coalesce(), shares);
        prop_assert_eq!(policy.may_lead(), shares && method == Method::GET);
        let cacheable = header_map(&[("cache-control", "public, max-age=60")]);
        let stores = storable(&policy, &request, StatusCode::OK, &cacheable).is_some();
        prop_assert_eq!(stores, may_store);
    }

    #[test]
    fn a_304_replaces_every_field_it_names_and_no_other(
        stored in vec((select(vec!["etag", "cache-control", "x-a", "x-b"]), "[a-z]{1,3}"), 0..8),
        update in vec((select(vec!["etag", "cache-control", "x-a", "x-new"]), "[a-z]{1,3}"), 0..5),
    ) {
        let as_fields = |fields: &[(&'static str, String)]| -> Fields {
            let fields: Vec<(&str, &str)> = fields.iter().map(|(n, v)| (*n, v.as_str())).collect();
            fields_of(&fields)
        };
        let (stored, update) = (as_fields(&stored), as_fields(&update));

        let updated = updated_fields(&stored, &update);

        for name in ["etag", "cache-control", "x-a", "x-b", "x-new"] {
            let source = if values(&update, name).is_empty() { &stored } else { &update };
            prop_assert_eq!(values(&updated, name), values(source, name));
        }
    }

    #[test]
    fn a_304_keeps_the_entry_only_while_it_may_be_stored(
        cache_control in cache_control(3),
        set_cookie in any::<bool>(),
        credentials in option::of(select(vec!["authorization", "cookie"])),
    ) {
        let store = store();
        insert_tagged(&store, "stored");
        let plain = HeaderMap::new();
        let entry = stale_entry(&store, &page(), &plain);
        let request = header_map(&credentials.map(|name| (name, "secret")).into_iter().collect::<Vec<_>>());
        let policy = RequestPolicy::new(&Method::GET, &request);
        let update = not_modified(&cache_control, set_cookie);

        let answer = store.freshen(&entry, &policy, &request, &update, None);

        // a 304 without Cache-Control leaves the stored `public, max-age=60`
        let replaces_cache_control = !cache_control.lines.is_empty();
        let keeps = !set_cookie
            && (!replaces_cache_control
                || (!cache_control.forbids_storing()
                    && cache_control.lifetime().is_some_and(|lifetime| lifetime > 0)
                    && (credentials.is_none() || cache_control.has_public())));
        prop_assert_eq!(found(&store, &page(), &plain).is_some(), keeps);
        prop_assert_eq!(&answer.body[..], b"stored");
        prop_assert_eq!(values(&answer.headers, "etag"), [&HeaderValue::from_static("\"v1\"")]);
        if replaces_cache_control {
            prop_assert_eq!(values(&answer.headers, "cache-control"), values(&update, "cache-control"));
        }
    }

    #[test]
    fn a_late_304_leaves_a_newer_response_in_place(
        cache_control in cache_control(3),
        set_cookie in any::<bool>(),
    ) {
        let store = store();
        insert_tagged(&store, "old");
        let request = HeaderMap::new();
        let entry = stale_entry(&store, &page(), &request);
        insert_tagged(&store, "new");
        let policy = RequestPolicy::new(&Method::GET, &request);

        let answer = store.freshen(&entry, &policy, &request, &not_modified(&cache_control, set_cookie), None);

        prop_assert_eq!(&answer.body[..], b"old");
        prop_assert_eq!(found(&store, &page(), &request), Some(Bytes::from_static(b"new")));
    }

    #[test]
    fn a_request_max_age_is_met_only_by_a_response_no_older(age in 1u64..60, max_age in 0u64..60) {
        // a response stored at exactly the limit is past it as soon as the
        // clock moves, so that case has no fixed answer
        prop_assume!(age != max_age);
        let started = Instant::now();
        let store = store();
        let age_text = age.to_string();
        let response = header_map(&[("cache-control", "max-age=1000"), ("age", age_text.as_str())]);
        let request = HeaderMap::new();
        prop_assert!(insert(&store, &page(), &request, &response, Fields::new(), "stored"));

        let limited = store.lookup(&page(), &request, Some(Duration::from_secs(max_age)));
        let unlimited = store.lookup(&page(), &request, None);
        // the limits are whole seconds apart from the stored age
        prop_assume!(started.elapsed() < Duration::from_secs(1));

        prop_assert_eq!(matches!(limited, Some(Lookup::Fresh(_))), age < max_age);
        prop_assert!(matches!(unlimited, Some(Lookup::Fresh(_))));
    }

    #[test]
    fn stale_windows_open_only_after_the_lifetime_and_never_under_must_revalidate(
        elapsed in 0u32..10,
        ttl in 0u32..10,
        while_revalidate in 0u32..10,
        if_error in 0u32..10,
        must_revalidate in any::<bool>(),
    ) {
        let stale = StaleRules {
            while_revalidate: UNIT * while_revalidate,
            if_error: UNIT * if_error,
            must_revalidate,
        };
        let built = Instant::now();
        let response = stored_response(UNIT * elapsed, UNIT * ttl, stale);
        prop_assume!(response.is_some());
        let response = response.unwrap();

        let fresh = response.is_fresh();
        let while_revalidating = response.may_serve_while_revalidating();
        let on_error = response.may_serve_on_error();
        // the response was built half a step from every boundary
        prop_assume!(built.elapsed() < UNIT / 2);

        let stale_for = elapsed.checked_sub(ttl);
        prop_assert_eq!(fresh, stale_for.is_none());
        prop_assert_eq!(
            while_revalidating,
            !must_revalidate && stale_for.is_some_and(|s| s < while_revalidate)
        );
        prop_assert_eq!(
            on_error,
            !must_revalidate && stale_for.is_some_and(|s| s < if_error)
        );
    }

    #[test]
    fn a_stale_response_is_kept_no_longer_than_the_store_allows(
        while_revalidate in 0u64..1000,
        if_error in 0u64..1000,
        must_revalidate in any::<bool>(),
        has_validator in any::<bool>(),
        cap in 0u64..600,
    ) {
        let stale = StaleRules {
            while_revalidate: Duration::from_secs(while_revalidate),
            if_error: Duration::from_secs(if_error),
            must_revalidate,
        };
        let cap = Duration::from_secs(cap);

        let grace = stale.grace(has_validator, cap);

        prop_assert!(grace <= cap);
        if must_revalidate && !has_validator {
            prop_assert_eq!(grace, Duration::ZERO);
        }
    }
}
