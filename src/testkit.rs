//! Live tests against the throwaway test server (a local container), never
//! a real one: `RIGS_TEST_KEY=/path/to/key cargo test -- --ignored live_`.

use crate::ssh::Session;
use crate::store::{Auth, Server};
use std::sync::Arc;

pub fn server() -> Option<Server> {
    let key = std::env::var("RIGS_TEST_KEY").ok()?;
    let mut s = Server::new();
    s.name = "rigs-test".into();
    s.host = "127.0.0.1".into();
    s.port = std::env::var("RIGS_TEST_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(2222);
    s.user = "tester".into();
    s.auth = Auth::Key { path: key };
    Some(s)
}

pub fn session() -> Option<Arc<Session>> {
    let s = server()?;
    assert_eq!(s.host, "127.0.0.1", "live tests only run against the local test server");
    Some(Session::connect(s).expect("connect to the test server"))
}

pub fn sh(s: &Session, script: &str) -> String {
    let o = s.exec(script).expect("exec");
    format!("{}{}", o.stdout, o.stderr)
}
