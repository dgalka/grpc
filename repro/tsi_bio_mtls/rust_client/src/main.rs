use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::rt::TokioIo;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity, Uri};
use tower::service_fn;

pub mod wordcount {
    tonic::include_proto!("wordcount");
}

use wordcount::WordCountRequest;
use wordcount::word_count_service_client::WordCountServiceClient;

fn build_text_payload(target_bytes: usize) -> (String, u64) {
    let word = "hello ";
    let mut text = String::with_capacity(target_bytes + word.len());
    let mut words = 0u64;
    while text.len() + word.len() <= target_bytes {
        text.push_str(word);
        words += 1;
    }
    if text.is_empty() {
        text.push_str("hi");
        words = 1;
    }
    (text, words)
}

/// Wrapper around `TcpStream` that coalesces the client's final TLS 1.3
/// handshake flight (`Certificate` + `CertificateVerify` + `ClientFinished`)
/// with the immediately-pipelined HTTP/2 request frames into a single TCP write.
///
/// This deterministically reproduces on loopback what happens naturally on a
/// busy server, TCP GRO/Nagle coalesced link, or proxy/tunnel when the server
/// reads `ClientFinished` and >17 KiB of pipelined HTTP/2 data in one `recv()`.
struct HandshakeCoalescingStream {
    inner: TcpStream,
    saw_server_flight: bool,
    coalescing_done: bool,
    hold_buf: Vec<u8>,
    flush_offset: usize,
    flushing_hold: bool,
    flush_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl HandshakeCoalescingStream {
    fn new(inner: TcpStream) -> Self {
        Self {
            inner,
            saw_server_flight: false,
            coalescing_done: false,
            hold_buf: Vec::new(),
            flush_offset: 0,
            flushing_hold: false,
            flush_deadline: None,
        }
    }

    fn poll_drain_hold_buf(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.flush_offset < self.hold_buf.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.hold_buf[self.flush_offset..]) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to flush coalesced handshake bytes",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    self.flush_offset += n;
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        self.hold_buf.clear();
        self.flush_offset = 0;
        self.flushing_hold = false;
        self.coalescing_done = true;
        self.flush_deadline = None;
        Poll::Ready(Ok(()))
    }
}

impl AsyncRead for HandshakeCoalescingStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // If we buffered a small post-ServerHello flight (e.g. a small request
        // that never exceeded the coalesce threshold), flush once the short
        // coalescing window expires so small requests complete normally.
        if !self.coalescing_done && !self.hold_buf.is_empty() {
            if self.flushing_hold {
                let _ = self.poll_drain_hold_buf(cx)?;
            } else if let Some(sleep) = self.flush_deadline.as_mut() {
                if sleep.as_mut().poll(cx).is_ready() {
                    self.flushing_hold = true;
                    let _ = self.poll_drain_hold_buf(cx)?;
                }
            }
        }

        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res {
            if buf.filled().len() > before {
                self.saw_server_flight = true;
            }
        }
        res
    }
}

impl AsyncWrite for HandshakeCoalescingStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.flushing_hold {
            match self.poll_drain_hold_buf(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }

        if self.saw_server_flight && !self.coalescing_done {
            self.hold_buf.extend_from_slice(buf);
            if self.flush_deadline.is_none() {
                self.flush_deadline = Some(Box::pin(tokio::time::sleep(Duration::from_millis(5))));
            }
            // Once we have buffered >24 KiB (ClientFinished + pipelined HTTP/2
            // application data), flush everything in a single contiguous burst.
            if self.hold_buf.len() >= 24 * 1024 {
                self.flushing_hold = true;
                let _ = self.poll_drain_hold_buf(cx)?;
            }
            return Poll::Ready(Ok(buf.len()));
        }

        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.flushing_hold {
            match self.poll_drain_hold_buf(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        // Keep ClientFinished buffered across tokio-rustls's handshake flush so
        // hyper's immediately-following HTTP/2 request joins the same TCP burst.
        if self.saw_server_flight && !self.coalescing_done {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.hold_buf.is_empty() {
            self.flushing_hold = true;
            match self.poll_drain_hold_buf(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

fn load_tls13_only_connector(
    certs_dir: &PathBuf,
) -> Result<TlsConnector, Box<dyn std::error::Error>> {
    let ca_certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(certs_dir.join("ca.crt"))?
            .collect::<Result<Vec<_>, _>>()?;
    let mut roots = RootCertStore::empty();
    for cert in ca_certs {
        roots.add(cert)?;
    }

    let client_certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(certs_dir.join("client.crt"))?
            .collect::<Result<Vec<_>, _>>()?;
    let client_key = PrivateKeyDer::from_pem_file(certs_dir.join("client.key"))?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_client_auth_cert(client_certs, client_key)?;
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn connect_tls13_coalesced_lazy(
    addr: String,
    connector: TlsConnector,
) -> Result<WordCountServiceClient<tonic::transport::Channel>, Box<dyn std::error::Error>> {
    let port = addr.rsplit(':').next().unwrap_or("50051");
    let endpoint = Endpoint::from_shared(format!("http://localhost:{port}"))?
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10));

    let channel = endpoint.connect_with_connector_lazy(service_fn(move |_uri: Uri| {
        let addr = addr.clone();
        let connector = connector.clone();
        async move {
            let tcp = TcpStream::connect(&addr).await?;
            let coalescing = HandshakeCoalescingStream::new(tcp);
            let server_name = ServerName::try_from("localhost")
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            let tls_stream = connector.connect(server_name, coalescing).await?;
            Ok::<_, io::Error>(TokioIo::new(tls_stream))
        }
    }));

    Ok(WordCountServiceClient::new(channel))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let addr = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:50051".to_string());
    let certs_dir = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("../certs"));

    let port = addr.rsplit(':').next().unwrap_or("50051");
    let https_uri = format!("https://localhost:{port}");

    println!(
        "Rust tonic 0.14.9 + rustls 0.23.46 client -> C++ mTLS TLS 1.3 server at {addr}"
    );

    let _ = rustls::crypto::ring::default_provider().install_default();

    let ca_pem = std::fs::read(certs_dir.join("ca.crt"))?;
    let client_cert_pem = std::fs::read(certs_dir.join("client.crt"))?;
    let client_key_pem = std::fs::read(certs_dir.join("client.key"))?;

    let tonic_tls = ClientTlsConfig::new()
        .domain_name("localhost")
        .ca_certificate(Certificate::from_pem(ca_pem))
        .identity(Identity::from_pem(client_cert_pem, client_key_pem));

    let sizes = [
        64usize,
        1024,
        8 * 1024,
        14 * 1024,
        20 * 1024,
        32 * 1024,
        64 * 1024,
    ];

    // -------------------------------------------------------------------------
    // Phase 1: Single reused standard tonic mTLS channel across payload sizes.
    // Once the TLS 1.3 handshake finishes on the first small request, payloads
    // of any size succeed.
    // -------------------------------------------------------------------------
    println!("\n=== Phase 1: Reused standard tonic mTLS channel (64 B .. 64 KiB) ===");
    let reused_channel = Endpoint::from_shared(https_uri.clone())?
        .tls_config(tonic_tls.clone())?
        .connect()
        .await?;
    let mut reused_client = WordCountServiceClient::new(reused_channel);

    for &size in &sizes {
        let (text, expected_words) = build_text_payload(size);
        let resp = reused_client
            .count_words(WordCountRequest { text })
            .await?
            .into_inner();
        println!(
            "  [reused   ] payload={size:>6} B -> OK (words={}, expected={expected_words})",
            resp.word_count
        );
        assert_eq!(resp.word_count, expected_words);
    }

    // -------------------------------------------------------------------------
    // Phase 2: 100% standard tonic ClientTlsConfig with connect_lazy() in
    // concurrent bursts across payload sizes (no custom connector/stream).
    // Payloads <= 14 KiB stay within the 17 KiB BoringSSL BIO pair and always
    // succeed; payloads >= 24 KiB trigger "Could not write to memory BIO." on
    // the C++ server whenever ClientFinished + HTTP/2 DATA coalesce in one read.
    // -------------------------------------------------------------------------
    println!("\n=== Phase 2: Vanilla tonic ClientTlsConfig + connect_lazy() bursts ===");
    let burst_sizes = [1024usize, 8 * 1024, 14 * 1024, 24 * 1024, 32 * 1024, 64 * 1024];
    let concurrency = 24usize;
    let mut phase2_failures = 0usize;

    for &size in &burst_sizes {
        let mut handles = Vec::with_capacity(concurrency);
        for _ in 0..concurrency {
            let uri = https_uri.clone();
            let tls = tonic_tls.clone();
            handles.push(tokio::spawn(async move {
                let (text, expected_words) = build_text_payload(size);
                let channel = Endpoint::from_shared(uri)
                    .map_err(|e| e.to_string())?
                    .tls_config(tls)
                    .map_err(|e| e.to_string())?
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(10))
                    .connect_lazy();
                let mut client = WordCountServiceClient::new(channel);
                let resp = client
                    .count_words(WordCountRequest { text })
                    .await
                    .map_err(|s| format!("{:?}: {}", s.code(), s.message()))?
                    .into_inner();
                if resp.word_count != expected_words {
                    return Err(format!(
                        "word count mismatch: got {}, expected {expected_words}",
                        resp.word_count
                    ));
                }
                Ok::<(), String>(())
            }));
        }

        let mut ok = 0usize;
        let mut failed = 0usize;
        let mut sample_err = None;
        for h in handles {
            match h.await? {
                Ok(()) => ok += 1,
                Err(e) => {
                    failed += 1;
                    if sample_err.is_none() {
                        sample_err = Some(e);
                    }
                }
            }
        }
        phase2_failures += failed;
        if let Some(err) = sample_err {
            println!(
                "  [vanilla  ] payload={size:>6} B -> {ok:>2}/{concurrency} OK, {failed:>2}/{concurrency} FAILED (e.g. {err})"
            );
        } else {
            println!("  [vanilla  ] payload={size:>6} B -> {ok:>2}/{concurrency} OK,  0/{concurrency} FAILED");
        }
    }

    // -------------------------------------------------------------------------
    // Phase 3: Deterministic single-request sweep using explicit TLS 1.3-only
    // rustls + HandshakeCoalescingStream, clearly showing the 17 KiB BIO cliff.
    // -------------------------------------------------------------------------
    println!("\n=== Phase 3: Deterministic TLS 1.3 pipelined sweep (single request per size) ===");
    let connector = load_tls13_only_connector(&certs_dir)?;
    let mut phase3_failures = 0usize;
    for &size in &sizes {
        let (text, expected_words) = build_text_payload(size);
        let mut client = connect_tls13_coalesced_lazy(addr.clone(), connector.clone()).await?;
        match client.count_words(WordCountRequest { text }).await {
            Ok(resp) => {
                let inner = resp.into_inner();
                println!(
                    "  [pipelined] payload={size:>6} B -> OK     (words={}, expected={expected_words})",
                    inner.word_count
                );
                assert_eq!(inner.word_count, expected_words);
            }
            Err(status) => {
                phase3_failures += 1;
                println!(
                    "  [pipelined] payload={size:>6} B -> FAILED ({:?}: {})",
                    status.code(),
                    status.message()
                );
            }
        }
    }

    println!(
        "\nSummary: Phase 2 vanilla failures = {phase2_failures}, Phase 3 deterministic failures = {phase3_failures}"
    );

    Ok(())
}
