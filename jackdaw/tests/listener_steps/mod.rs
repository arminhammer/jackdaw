pub mod grpc;
pub mod http;
pub mod workflow;

/// Waits until nothing accepts connections on `port`. The scenarios share their ports, and the listener of the one
/// before may still be shutting down: waiting for the port to accept connections would reach it, not the new listener.
pub async fn wait_until_free(port: u16) {
    let started = std::time::Instant::now();
    while tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_ok()
    {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "the listener on port {port} did not stop within 60s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Waits until something accepts connections on `port`. The workflow starts its listeners after `execute` returns, and
/// how long that takes depends on the machine, so a fixed delay is either too short or wasted time.
pub async fn wait_for_listener(port: u16) {
    let started = std::time::Instant::now();
    while tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_err()
    {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "no listener on port {port} after 60s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}
