use super::*;
use crate::store::Action;
use std::sync::Arc;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use tokio_rustls::{
    rustls::{crypto::ring, pki_types::PrivatePkcs8KeyDer, ServerConfig},
    TlsAcceptor,
};

#[test]
fn links_are_opt_out_and_public_https_only() {
    let body = "`https://code.test` <https://quiet.test> (https://example.test/wiki/A_(B)). https://second.test";
    assert_eq!(first(body).unwrap().as_str(), "https://example.test/wiki/A_(B)");
    for text in [
        "http://example.test",
        "https://user:secret@example.test",
        "https://example.test:8443",
        "https://localhost",
        "https://foo.local",
        "https://127.1",
        "https://[::1]",
        "https://169.254.169.254",
        "https://2130706433",
        "```\nhttps://code.test\n```",
    ] {
        assert!(first(text).is_none(), "{text}");
    }
}

#[test]
fn untrusted_metadata_is_text_only() {
    let url = Url::parse("https://example.test/test/").unwrap();
    let card = metadata(
        &url,
        br#"
        <title>Fallback</title><script>var x='<meta property="og:title" content="Wrong">'</script>
        <meta content="Hello &amp; goodbye" property="og:title">
        <meta NAME=description content='  &lt;img&gt;   hello '>
        <meta name="twitter:image" content="../thumb">
        <body><meta name="og:title" content="Injected">"#,
    )
    .unwrap();
    assert_eq!(card.title, "Hello & goodbye");
    assert_eq!(card.description, "<img> hello");
    assert_eq!(card.image.unwrap().as_str(), "https://example.test/thumb");
    assert!(metadata(&url, br#"<meta property="og:image" content="http://localhost/">"#).is_none());
    assert!(thumbnail(b"<svg>bad</svg>".to_vec()).is_none());
}

async fn headers(stream: &mut (impl AsyncRead + Unpin)) -> String {
    let mut input = BufReader::new(stream);
    let mut lines = String::new();
    while !lines.ends_with("\r\n\r\n") {
        assert_ne!(input.read_line(&mut lines).await.unwrap(), 0);
    }
    lines
}

// A local CONNECT proxy and two HTTPS origins, with a trust root scoped to
// this test's client. No external connections or production TLS overrides.
async fn proxy() -> (Client, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let pair =
        rcgen::generate_simple_self_signed(vec!["page.test".into(), "image.test".into()]).unwrap();
    let root = reqwest::Certificate::from_der(pair.cert.der()).unwrap();
    let client = builder(proxy).unwrap().add_root_certificate(root).build().unwrap();
    // Match reqwest's ring provider for the loopback-only test server.
    #[allow(deprecated)]
    let provider = ring::default_provider();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![pair.cert.der().clone()],
            PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let task = tokio::spawn(async move {
        for (host, path) in [
            ("page.test", "/start"),
            ("page.test", "/article"),
            ("image.test", "/image"),
            ("page.test", "/unsafe"),
        ] {
            let (mut conn, _) = listener.accept().await.unwrap();
            assert!(headers(&mut conn).await.starts_with(&format!("CONNECT {host}:443 ")));
            conn.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
            let mut conn = acceptor.accept(conn).await.unwrap();
            let request = headers(&mut conn).await.to_lowercase();
            assert!(request.starts_with(&format!("get {path} ")), "{request}");
            assert!(!request.contains("cookie:") && !request.contains("referer:"));
            let (status,data):(&str,&[u8]) = match path {
                "/start"=>("302 Found\r\nLocation: /article", b""),
                "/article"=>("200 OK\r\nContent-Type: text/html; charset=utf-8",
                    br#"<title>Relay &amp; friends</title><meta property="og:image" content="https://image.test/image">"#),
                "/image"=>("200 OK\r\nContent-Type: image/png",include_bytes!("../../assets/icon-192.png")),
                _=>("302 Found\r\nLocation: https://127.0.0.1/secret",b""),
            };
            conn.write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nSet-Cookie: a=b\r\n\r\n",
                    data.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            conn.write_all(data).await.unwrap();
            conn.shutdown().await.unwrap();
        }
        // The unsafe redirect must not make another CONNECT.
        assert!(tokio::time::timeout(Duration::from_millis(250), listener.accept()).await.is_err());
    });
    (client, task)
}

#[tokio::test(flavor = "current_thread")]
async fn previews_follow_the_message() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (client, proxy) = proxy().await;
            let app = crate::test_workspace(Some(client.clone()));
            let person = |name| User {
                id: store::person(&app.db.borrow(), name, Some(name)).unwrap().unwrap(),
                local: false,
                edit: true,
            };
            let (alice, bob, other) = (person("alice"), person("bob"), person("other"));
            let room = app.apply(alice, Action::Direct { person: bob.id }, None).unwrap()["room"]
                .as_i64()
                .unwrap();
            let link = "https://page.test/start#private";
            let id = app
                .apply(
                    alice,
                    Action::Send {
                        room,
                        parent: None,
                        body: link.into(),
                        nonce: "1".into(),
                        file: None,
                    },
                    None,
                )
                .unwrap()["id"]
                .as_i64()
                .unwrap();
            let count = || {
                app.db
                    .borrow()
                    .query_row("SELECT count(*) FROM link_previews", [], |r| r.get::<_, i64>(0))
                    .unwrap()
            };
            assert_eq!(count(), 0);
            for denied in [bob, other, User { edit: false, ..alice }] {
                assert!(manage(&app, denied, id, false, Some(link)).await.is_err());
            }
            assert!(manage(&app, alice, id, false, Some("https://changed.test")).await.is_err());
            manage(&app, alice, id, false, Some(link)).await.unwrap();
            let row =
                store::messages(&app.db.borrow(), "m.id=?2", [bob.id, id]).unwrap().pop().unwrap();
            assert_eq!(row["linkTitle"], "Relay & friends");
            let thumb = row["thumbnail"].as_i64().unwrap();
            assert!(image(&app.db.borrow(), bob.id, thumb).is_ok());
            assert!(image(&app.db.borrow(), other.id, thumb).is_err());
            app.apply(alice, Action::Edit { id, body: "Edited".into() }, None).unwrap();
            assert!(image(&app.db.borrow(), alice.id, thumb).is_err());
            assert_eq!(count(), 0);
            let id = app
                .apply(
                    alice,
                    Action::Send {
                        room: 1,
                        parent: None,
                        body: "https://page.test/unsafe".into(),
                        nonce: "2".into(),
                        file: None,
                    },
                    None,
                )
                .unwrap()["id"]
                .as_i64()
                .unwrap();
            assert_eq!(count(), 1);
            app.apply(alice, Action::Delete { id }, None).unwrap();
            assert_eq!(count(), 0);
            tokio::time::timeout(Duration::from_secs(4), proxy).await.unwrap().unwrap();
            assert_eq!(count(), 0);
        })
        .await
}
