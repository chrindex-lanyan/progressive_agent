use super::*;
use flate2::read::GzDecoder;
use std::io::Read;

const ASSETS: &[StaticAsset] = &[
    StaticAsset {
        path: "/static/app.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: "export const value = 'synthetic π fixture data';\n",
    },
    StaticAsset {
        path: "/",
        content_type: "text/html; charset=utf-8",
        body: "<!doctype html><title>Synthetic shell</title>",
    },
];

#[test]
fn entity_tags_handle_quotes_and_multiple_fields() {
    let tag = HeaderValue::from_static("\"selected\"");
    let mut headers = HeaderMap::new();
    assert!(!if_none_match_hits(&headers, &tag));
    headers.append(
        header::IF_NONE_MATCH,
        HeaderValue::from_static("\"first,part\""),
    );
    headers.append(
        header::IF_NONE_MATCH,
        HeaderValue::from_bytes(b"\"\xff\", W/\"selected\"").unwrap(),
    );
    assert!(if_none_match_hits(&headers, &tag));
    for bad in [
        "\"not,selected\"",
        "*, \"stale\"",
        "w/\"selected\"",
        "\"selected\" trailing",
    ] {
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static(bad));
        assert!(!if_none_match_hits(&headers, &tag), "{bad}");
    }
    headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
    assert!(if_none_match_hits(&headers, &tag));
}

async fn fixture() -> (reqwest::Client, String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = public_router(Router::new(), ASSETS);
    let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .no_gzip()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    (client, url, serving)
}

fn decode(bytes: &[u8]) -> String {
    let mut decoded = String::new();
    GzDecoder::new(bytes).read_to_string(&mut decoded).unwrap();
    decoded
}

#[tokio::test]
async fn negotiates_identity_gzip_and_unacceptable_requests() {
    let (client, base, serving) = fixture().await;
    let url = format!("{base}{}", ASSETS[0].path);
    for (fields, expected) in [
        (&[][..], Some(false)),
        (&[""], Some(false)),
        (&["br, deflate"], Some(false)),
        (&["gzip"], Some(true)),
        (&["x-gzip, identity;q=0"], Some(true)),
        (&["X-GzIp;q=0, *;q=1"], Some(false)),
        (&["X-GZIP;q=0", "identity;q=0, *;q=1"], None),
        // Duplicate spellings share the existing maximum-explicit-quality rule.
        (&["X-gzip;q=0.8", "gzip;q=0.2, identity;q=0.5"], Some(true)),
        (&["gzip;q=0.8", "x-GZIP;q=0.2, identity;q=0.5"], Some(true)),
        (&[" GZIP ; Q=1.000, identity;q=0.999"], Some(true)),
        (&["gzip;q=0.999"], Some(false)),
        (&["gzip;q=0.001", "identity;q=0."], Some(true)),
        (&["gzip;q=0.8, identity;q=0.8"], Some(true)),
        (&["*"], Some(true)),
        (&["*;q=0.1"], Some(false)),
        (&["*;q=0.1, identity;q=0"], Some(true)),
        (&["*;q=0, gzip;q=0.1"], Some(true)),
        (&["*;q=0, identity;q=0.1"], Some(false)),
        (&["gzip;q=0, *;q=1"], Some(false)),
        (&["gzip;q=0, identity;q=0, *;q=1"], None),
        (&["*;q=0"], None),
        (&["br, identity;q=0"], None),
        (&["gzip;q=0.000", "identity;q=0.000"], None),
        (&["identity;q=0, gzip;q=0.0001"], None),
        (&["identity;q=0, gzip;q=1.001"], None),
        (&["identity;q=0, gzip;q=.5"], None),
        (&["identity;q=0, gzip;q=NaN"], None),
        (&["identity;q=0, gzip;q=1e0"], None),
    ] {
        let mut request = client.get(&url);
        for field in fields {
            request = request.header(header::ACCEPT_ENCODING, *field);
        }
        let response = request.send().await.unwrap();
        let headers = response.headers();
        assert_eq!(headers[header::VARY], "Accept-Encoding", "{fields:?}");
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        let Some(gzipped) = expected else {
            assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE, "{fields:?}");
            assert!(!headers.contains_key(header::ETAG));
            assert!(!headers.contains_key(header::CONTENT_ENCODING));
            assert_eq!(headers[header::CONTENT_LENGTH], "0");
            assert!(response.bytes().await.unwrap().is_empty());
            continue;
        };
        assert_eq!(response.status(), StatusCode::OK, "{fields:?}");
        assert_eq!(headers[header::CONTENT_TYPE], ASSETS[0].content_type);
        assert_eq!(
            headers.get(header::CONTENT_ENCODING),
            gzipped.then_some(&HeaderValue::from_static("gzip")),
            "{fields:?}"
        );
        let etag = headers[header::ETAG].clone();
        let len: usize = headers[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let payload = response.bytes().await.unwrap();
        assert_eq!(len, payload.len());
        assert_eq!(etag, format!("\"{:x}\"", Sha256::digest(&payload)));
        if gzipped {
            assert_eq!(decode(&payload), ASSETS[0].body);
        } else {
            assert_eq!(payload.as_ref(), ASSETS[0].body.as_bytes());
        }
    }
    serving.abort();
}

#[tokio::test]
async fn conditional_and_head_requests_select_the_same_variant_as_get() {
    let (client, base, serving) = fixture().await;
    let url = format!("{base}{}", ASSETS[0].path);
    let identity = client
        .get(&url)
        .header(header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .unwrap();
    let gzip = client
        .get(&url)
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_ne!(
        identity.headers()[header::ETAG],
        gzip.headers()[header::ETAG]
    );
    for (encoding, selected, other) in [
        ("identity", &identity, &gzip),
        ("gzip", &gzip, &identity),
        ("x-gzip", &gzip, &identity),
    ] {
        let tag = &selected.headers()[header::ETAG];
        let selected_tag = tag.to_str().unwrap();
        let other_tag = &other.headers()[header::ETAG];
        let head = client
            .head(&url)
            .header(header::ACCEPT_ENCODING, encoding)
            .send()
            .await
            .unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        for name in [
            header::CONTENT_TYPE,
            header::CONTENT_ENCODING,
            header::CONTENT_LENGTH,
            header::VARY,
            header::ETAG,
            header::CACHE_CONTROL,
        ] {
            assert_eq!(
                head.headers().get(&name),
                selected.headers().get(&name),
                "{encoding}, {name}"
            );
        }
        assert!(head.bytes().await.unwrap().is_empty());
        for method in [reqwest::Method::GET, reqwest::Method::HEAD] {
            let conditional = client
                .request(method.clone(), &url)
                .header(header::ACCEPT_ENCODING, encoding)
                .header(header::IF_NONE_MATCH, other_tag)
                .header(
                    header::IF_NONE_MATCH,
                    format!("\"comma,tag\", W/{selected_tag}"),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(conditional.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(conditional.headers()[header::ETAG], *tag);
            assert_eq!(conditional.headers()[header::VARY], "Accept-Encoding");
            assert_eq!(conditional.headers()[header::CACHE_CONTROL], "no-cache");
            assert!(!conditional.headers().contains_key(header::CONTENT_LENGTH));
            assert!(conditional.bytes().await.unwrap().is_empty());
            let mismatched = client
                .request(method, &url)
                .header(header::ACCEPT_ENCODING, encoding)
                .header(header::IF_NONE_MATCH, other_tag)
                .send()
                .await
                .unwrap();
            assert_eq!(mismatched.status(), StatusCode::OK);
            assert_eq!(mismatched.headers()[header::ETAG], *tag);
        }
    }
    let rejected_head = client
        .head(&url)
        .header(header::ACCEPT_ENCODING, "*;q=0")
        .header(header::IF_NONE_MATCH, "*")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected_head.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(rejected_head.headers()[header::VARY], "Accept-Encoding");
    assert_eq!(rejected_head.headers()[header::CONTENT_LENGTH], "0");
    assert!(!rejected_head.headers().contains_key(header::ETAG));
    assert!(rejected_head.bytes().await.unwrap().is_empty());
    let html = client
        .get(&base)
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(header::IF_NONE_MATCH, "*")
        .send()
        .await
        .unwrap();
    assert_eq!(html.status(), StatusCode::OK);
    assert_eq!(html.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(html.headers()[header::CONTENT_ENCODING], "gzip");
    assert_eq!(html.headers()[header::VARY], "Accept-Encoding");
    assert!(!html.headers().contains_key(header::ETAG));
    assert_eq!(decode(&html.bytes().await.unwrap()), ASSETS[1].body);
    serving.abort();
}

#[tokio::test]
async fn bundled_web_fonts_serve_raw_with_etag_and_404_on_unknown() {
    let (client, base, serving) = fixture().await;
    for (name, min_len) in [
        ("HarmonyOS_Sans_SC_Regular.ttf", 1_000_000usize),
        ("HarmonyOS_Sans_SC_Medium.ttf", 1_000_000),
        ("HarmonyOS_Sans_SC_Bold.ttf", 1_000_000),
        ("NotoSansMono-Regular.ttf", 100_000),
        ("NotoSansMono-Bold.ttf", 100_000),
    ] {
        let url = format!("{base}/static/fonts/{name}");
        let response = client
            .get(&url)
            .header(header::ACCEPT_ENCODING, "gzip, deflate, br")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{name}");
        assert_eq!(response.headers()[header::CONTENT_TYPE], "font/ttf");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=604800"
        );
        assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
        let etag = response.headers()[header::ETAG].clone();
        let len: usize = response.headers()[header::CONTENT_LENGTH]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let payload = response.bytes().await.unwrap();
        assert_eq!(len, payload.len());
        assert!(payload.len() > min_len, "{name} should be unmodified TTF");
        assert_eq!(
            &payload[..4],
            b"\x00\x01\x00\x00",
            "{name} TTF sfnt header must be intact"
        );
        assert_eq!(etag, format!("\"{:x}\"", Sha256::digest(&payload)));

        let head = client.head(&url).send().await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(head.headers()[header::ETAG], etag);
        assert_eq!(head.headers()[header::CONTENT_LENGTH], len.to_string());
        assert!(head.bytes().await.unwrap().is_empty());

        let cached = client
            .get(&url)
            .header(header::IF_NONE_MATCH, etag.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::ETAG], etag);
    }

    let unacceptable = client
        .get(format!("{base}/static/fonts/NotoSansMono-Regular.ttf"))
        .header(header::ACCEPT_ENCODING, "gzip, identity;q=0")
        .send()
        .await
        .unwrap();
    assert_eq!(unacceptable.status(), StatusCode::NOT_ACCEPTABLE);
    assert_eq!(unacceptable.headers()[header::CACHE_CONTROL], "no-cache");
    assert_eq!(unacceptable.headers()[header::VARY], "Accept-Encoding");

    let missing = client
        .get(format!("{base}/static/fonts/does-not-exist.ttf"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    serving.abort();
}
