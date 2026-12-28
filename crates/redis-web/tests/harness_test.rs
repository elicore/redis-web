mod support;

use support::process_harness::pick_unused_local_port;

#[test]
fn test_pick_unused_local_port_returns_bindable_port() {
    let port = pick_unused_local_port();
    assert_ne!(port, 0);

    let listener = std::net::TcpListener::bind(("127.0.0.1", port))
        .expect("port returned by pick_unused_local_port should be bindable");
    assert_eq!(listener.local_addr().unwrap().port(), port);
}
