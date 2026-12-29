//! What a sandbox reaches: a profile's addresses, its services and the package mirror.

use crate::world::{World, docker, enabled, proxied, sandbox};
use andaime_proto::{EgressTotals, Network, Sandbox, ServiceAccess, ServiceVar};
use andaime_worker::executor::Call;
use andaime_worker::services::Relay;
use serde_json::json;
use std::time::Duration;

/// A web server on the worker's loopback answering every request with `body`.
pub(super) async fn web_server(body: &'static str) -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).await.unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let reply =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(reply.as_bytes()).await;
            });
        }
    });
    addr
}

#[tokio::test]
async fn the_proxy_network_reaches_only_what_the_profile_allows() {
    if !enabled("the_proxy_network_reaches_only_what_the_profile_allows") {
        return;
    }
    // Names may lead to this machine here: the allowed host is the test's own server.
    let w = World::with(|s| s.egress_private_names = true);
    let caps = w.ex.sandboxes().probe().await;
    assert!(caps.ready && caps.egress, "the image has the relay: {caps:?}");
    let server = web_server("hello from the allowed host").await;
    let port = server.port();
    let allowed = format!("localhost:{port}");
    let sb = || proxied("a", "web", &[&allowed]);
    // `no_proxy` is emptied so that even loopback names go through the proxy, as any host does.
    let via = "no_proxy= NO_PROXY= curl -sS --max-time 20";

    // The allowed name, by plain HTTP forwarding and through a CONNECT tunnel.
    let (out, result) = w
        .sh_in(sb(), &format!("{via} http://localhost:{port}/; echo; {via} --proxytunnel http://localhost:{port}/"))
        .await;
    assert_eq!(out, "hello from the allowed host\nhello from the allowed host");
    assert_eq!(result.metadata["egress"], json!({"profile": "web", "allowed": 2, "blocked": 0}));

    // The same server by its address, another address, another name, and HTTPS to it: refused.
    let code = format!("{via} -o /dev/null -w '%{{http_code}}\\n'");
    let (out, result) = w
        .sh_in(
            sb(),
            &format!(
                "{code} http://127.0.0.1:{port}/; {code} http://192.0.2.1/; {code} http://example.com/; \
                 {via} https://example.com/ 2>&1 | grep -o 'CONNECT tunnel failed, response 403' || true"
            ),
        )
        .await;
    assert_eq!(out, "403\n403\n403\nCONNECT tunnel failed, response 403", "{out}");
    let egress = &result.metadata["egress"];
    assert_eq!((egress["allowed"].as_u64(), egress["blocked"].as_u64()), (Some(0), Some(4)), "{egress}");
    assert_eq!(
        egress["blocked_hosts"],
        json!([format!("127.0.0.1:{port}"), "192.0.2.1:80", "example.com:80", "example.com:443"])
    );

    // Around the proxy there is nothing: no route, no name service, only loopback.
    let started = std::time::Instant::now();
    let (out, _) = w
        .sh_in(sb(), "curl -sS --noproxy '*' --max-time 10 http://192.0.2.1/ >/dev/null 2>&1 && echo reached || echo no-route; getent hosts example.com || echo no-dns; ls /sys/class/net")
        .await;
    assert_eq!(out, "no-route\nno-dns\nlo");
    assert!(started.elapsed() < Duration::from_secs(10), "it failed at once, not by timing out");

    // A new profile applies to the next request, in the same container.
    let host = w.sh_in(sb(), "hostname").await.0;
    let (out, _) =
        w.sh_in(proxied("a", "closed", &["example.org"]), &format!("hostname; {code} http://localhost:{port}/")).await;
    assert_eq!(out, format!("{host}\n403"));
    assert_eq!(w.ex.sandboxes().egress().usage_of("a"), Some(EgressTotals { allowed: 2, blocked: 5 }));
    assert_eq!(w.ex.sandboxes().egress().totals(), EgressTotals { allowed: 2, blocked: 5 });

    // Back to no network: the proxy stops, and with it the folder the container mounted.
    let dir = w.ex.sandboxes().egress().dir_of("a");
    assert!(dir.join("proxy.sock").exists());
    let out = w.shell("a", &format!("{code} http://localhost:{port}/")).await;
    assert!(out.content.contains("000"), "{}", out.content);
    assert!(out.metadata.get("egress").is_none());
    assert!(!dir.exists());
}

/// The relay answers by itself while no controller has welcomed its worker, which is enough to see
/// who reaches it.
#[tokio::test]
async fn a_command_reaches_its_services_from_its_network_and_only_it_has_their_address() {
    const CODE: &str = "c0de-of-this-one-call";
    if !enabled("a_command_reaches_its_services_from_its_network_and_only_it_has_their_address") {
        return;
    }
    let mirror = tempfile::tempdir().unwrap();
    let relay = Relay::new("127.0.0.1:1", 0, mirror.path());
    let w = World::built(|_| {}, |ex| ex.with_relay(std::sync::Arc::clone(&relay)));
    let access = || {
        let vars = vec![ServiceVar { env: "TEST_API_URL".into(), service: "api".into() }];
        Some(Box::new(ServiceAccess { token: format!("x_1.{CODE}"), vars }))
    };
    let with_services = |sandbox: Sandbox, command: &str| Call {
        services: access(),
        ..w.call(sandbox, "shell", json!({"command": command}))
    };
    let on_bridge = || Sandbox { network: Network::Default, ..sandbox("a") };
    let by_proxy = || proxied("b", "closed", &["example.org"]);
    let gateway = docker(&["network", "inspect", "bridge", "--format", "{{(index .IPAM.Config 0).Gateway}}"]);
    // npm and pip are sent to the worker's package mirror, where the sandbox has it.
    let told = r#"cat "$NPM_CONFIG_GLOBALCONFIG" /etc/pip.conf; pip3 config list"#;
    let said = w.run(w.call(on_bridge(), "shell", json!({"command": told})), None).await.content;
    for line in ["registry=http://GW:", "index-url = http://GW:", "global.index-url='http://GW:"] {
        assert!(said.contains(&line.replace("GW", &gateway)), "{line}: {said}");
    }
    let said = w.run(w.call(by_proxy(), "shell", json!({"command": told})), None).await.content;
    assert!(!said.contains("registry=") && !said.contains("index-url"), "{said}");
    let ask = "echo \"$TEST_API_URL\"; curl -sS --max-time 20 \"$TEST_API_URL/v1/x\"; echo";
    for (sandbox, at) in [(on_bridge(), gateway.as_str()), (by_proxy(), "127.0.0.1:3128")] {
        let agent = sandbox.name.clone();
        let said = w.run(with_services(sandbox.clone(), ask), None).await.content;
        assert!(said.contains(&format!("http://{at}")), "{agent}: {said}");
        assert!(said.contains(r#""code":"no_controller""#), "{agent} reaches the relay: {said}");
        assert!(said.contains("/x_1.***") && !said.contains(CODE), "{agent}: the code is not printed: {said}");
        // The container knows nothing of it, so neither does the next command.
        let inspected = docker(&["inspect", &w.container(&agent)]);
        assert!(!inspected.contains(CODE) && !inspected.contains("TEST_API_URL"), "{agent}");
        let next = w.run(w.call(sandbox, "shell", json!({"command": "echo \"[${TEST_API_URL-unset}]\""})), None).await;
        assert!(next.content.contains("[unset]"), "{agent}: {}", next.content);
    }
    // The relay's port on the bridge is not open on the machine's other addresses.
    let said = w.run(with_services(on_bridge(), "echo \"port=${TEST_API_URL##*:}\""), None).await.content;
    let port = said.split("port=").nth(1).and_then(|p| p.split('/').next()).unwrap().to_owned();
    assert!(tokio::net::TcpStream::connect(format!("{gateway}:{port}")).await.is_ok());
    assert!(tokio::net::TcpStream::connect(format!("127.0.0.1:{port}")).await.is_err());
    // Without a network there is no way, and the call says why.
    let none = w.run(with_services(sandbox("c"), "echo \"[${TEST_API_URL-unset}]\""), None).await.content;
    assert!(none.contains("[unset]") && none.contains("could not set $TEST_API_URL"), "{none}");
    relay.close().await;
}

/// npm, pip, pnpm and Yarn install real packages through the mirror, the second time from the worker's disk, and
/// no lock file says so. It asks the real registries, so it runs by hand.
#[tokio::test]
#[ignore = "needs the internet"]
async fn real_packages_come_through_the_mirror() {
    if !enabled("real_packages_come_through_the_mirror") {
        return;
    }
    let mirror = tempfile::tempdir().unwrap();
    let relay = Relay::new("127.0.0.1:1", 0, mirror.path());
    let w = World::built(|_| {}, |ex| ex.with_relay(std::sync::Arc::clone(&relay)));
    let installs = r#"set -e
        export HOME=$(mktemp -d); cd $(mktemp -d)
        curl -sSL https://nodejs.org/dist/v22.16.0/node-v22.16.0-linux-x64.tar.gz | tar -xz -C "$HOME" --strip-components=1
        export PATH="$HOME/bin:$PATH"
        echo '{"name":"t","version":"1.0.0","dependencies":{"is-odd":"3.0.1","esbuild":"0.21.5"}}' > package.json
        npm install --no-fund --no-audit > npm.log 2>&1 || { cat npm.log; exit 1; }
        cp package-lock.json lock.json; rm -rf node_modules; npm ci --no-fund --no-audit > npm.log 2>&1
        cmp lock.json package-lock.json
        npm audit --json > audit.json || true; grep -q vulnerabilities audit.json
        pip3 install -q --break-system-packages --target py ruff==0.6.9 six; py/bin/ruff --version
        rm -rf node_modules; npx --yes pnpm@10 install --reporter=silent
        rm -rf node_modules; npx --yes yarn@1.22.22 install --silent
        node -e 'require("is-odd")(3) || process.exit(1)'
        if grep "http://[0-9]" package-lock.json pnpm-lock.yaml yarn.lock; then exit 1; fi
        echo WELL"#;
    let on_bridge = |agent: &str| Sandbox { network: Network::Default, memory_mb: 2048, pids: 512, ..sandbox(agent) };
    for agent in ["a", "b"] {
        let begun = std::time::Instant::now();
        let call = Call {
            timeout: Duration::from_secs(300),
            ..w.call(on_bridge(agent), "shell", json!({"command": installs, "timeout_secs": 280}))
        };
        let said = w.run(call, None).await.content;
        eprintln!("{agent}: {:?}", begun.elapsed());
        assert!(said.contains("WELL"), "{agent}: {said}");
    }
    let kept = std::fs::read_dir(mirror.path().join("packages")).unwrap().count();
    assert!(kept > 10, "the worker keeps what was fetched: {kept}");
    relay.close().await;
}

#[tokio::test]
async fn a_name_that_leads_to_a_private_address_is_refused() {
    if !enabled("a_name_that_leads_to_a_private_address_is_refused") {
        return;
    }
    let w = World::new();
    let server = web_server("private").await;
    let port = server.port();
    let (out, result) = w
        .sh_in(
            proxied("a", "web", &[&format!("localhost:{port}")]),
            &format!("no_proxy= NO_PROXY= curl -sS -o /dev/null -w '%{{http_code}}' http://localhost:{port}/"),
        )
        .await;
    assert_eq!(out, "403");
    assert_eq!(result.metadata["egress"]["blocked"], 1);
}
