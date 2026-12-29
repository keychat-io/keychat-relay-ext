use super::*;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::{timeout, Instant},
};

async fn receive_request(listener: &TcpListener, expected: &str) -> BufReader<TcpStream> {
    let (socket, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(socket);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    assert_eq!(line.trim_end(), expected);
    let mut body_len = 0;
    loop {
        line.clear();
        assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("content-length") {
            body_len = value.trim().parse().unwrap();
        }
    }
    stream.read_exact(&mut vec![0; body_len]).await.unwrap();
    stream
}

async fn send_info(stream: &mut BufReader<TcpStream>) {
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\n{}")
        .await
        .unwrap();
}

async fn assert_closed(mut stream: BufReader<TcpStream>) {
    assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn swap_diagnostics_omit_mint_detail_and_status_controls_rejection() {
    let client = BatchMintTransport::new(Duration::from_secs(1));
    let url = Url::parse("http://127.0.0.1/v1/swap").unwrap();
    let mint_error = |status| HttpError::Status {
        status,
        message: r#"{"code":10001,"detail":"private mint response"}"#.into(),
    };
    let ambiguous = client
        .request::<(), _>(url.clone(), "swap", |_, _| async { Err(mint_error(502)) })
        .await
        .unwrap_err();
    assert!(!is_swap_proof_rejection(&ambiguous));
    let diagnostic = client.clone().take_diagnostic().unwrap();
    assert_eq!(diagnostic.status, Some(502));
    assert_eq!(diagnostic.cashu_code, Some(10001));
    assert_eq!(diagnostic.operation, "swap");
    assert_eq!(
        ambiguous.to_string(),
        "mint swap returned HTTP 502 (Cashu code 10001)"
    );
    assert!(client.take_diagnostic().is_none());

    let rejected = client
        .request::<(), _>(url, "swap", |_, _| async { Err(mint_error(400)) })
        .await
        .unwrap_err();
    assert!(is_swap_proof_rejection(&rejected));
    assert!(!rejected.to_string().contains("private mint response"));
}

#[tokio::test]
async fn cancelled_post_and_timed_out_body_close_sockets_without_poisoning_next_request() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let info = base.join("/v1/info").unwrap();
        let swap = base.join("/v1/swap").unwrap();
        let (post_seen_tx, post_seen_rx) = oneshot::channel();
        let server = async {
            let mut stream = receive_request(&listener, "GET /v1/info HTTP/1.1").await;
            send_info(&mut stream).await;
            assert_closed(stream).await;

            let stream = receive_request(&listener, "POST /v1/swap HTTP/1.1").await;
            post_seen_tx.send(()).unwrap();
            assert_closed(stream).await;

            let mut stream = receive_request(&listener, "GET /v1/info HTTP/1.1").await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{")
                .await
                .unwrap();
            assert_closed(stream).await;

            let mut stream = receive_request(&listener, "GET /v1/info HTTP/1.1").await;
            send_info(&mut stream).await;
            assert_closed(stream).await;
        };
        let client = async {
            let client = BatchMintTransport::new(Duration::from_millis(250));
            assert_eq!(
                client.http_get::<Value>(info.clone(), None).await.unwrap(),
                json!({})
            );
            let body = json!({});
            let mut swap = Box::pin(client.http_post::<_, Value>(swap, None, &body));
            tokio::select! {
                result = &mut swap => panic!("swap completed before cancellation: {result:?}"),
                seen = post_seen_rx => seen.unwrap(),
            }
            drop(swap);
            let result = client.http_get::<Value>(info.clone(), None).await;
            assert!(matches!(result, Err(HttpError::Other(message)) if message == "mint HTTP request timed out"));
            assert_eq!(client.http_get::<Value>(info, None).await.unwrap(), json!({}));
        };
        tokio::join!(server, client);
    })
    .await
    .expect("loopback request sequence stalled");
}

#[tokio::test]
async fn request_budget_survives_fresh_connections_and_cancelled_waiters() {
    timeout(Duration::from_secs(5), async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let info = Url::parse(&format!(
            "http://{}/v1/info",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db: Database = std::sync::Arc::new(
            cdk_sqlite::WalletSqliteDatabase::new(dir.path().join("budget.sqlite"))
                .await
                .unwrap(),
        );
        let config = RateLimitConfig::try_new(1, 120).unwrap();
        let transport = BatchMintTransport::new(Duration::from_millis(100)).with_budget(config, db);
        let clone = transport.clone();
        let server = async {
            for _ in 0..2 {
                let mut stream = receive_request(&listener, "GET /v1/info HTTP/1.1").await;
                send_info(&mut stream).await;
                assert_closed(stream).await;
            }
        };
        let client = async {
            transport
                .http_get::<Value>(info.clone(), None)
                .await
                .unwrap();
            let started = Instant::now();
            assert!(timeout(
                Duration::from_millis(50),
                clone.http_get::<Value>(info.clone(), None)
            )
            .await
            .is_err());
            timeout(
                Duration::from_millis(825),
                transport.http_get::<Value>(info, None),
            )
            .await
            .expect("cancelled waiter consumed the following slot")
            .unwrap();
            assert!(started.elapsed() >= Duration::from_millis(400));
        };
        tokio::join!(server, client);
    })
    .await
    .expect("loopback budget sequence stalled");
}
