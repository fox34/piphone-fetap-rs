//! Loopback-only regression coverage for registrar identity versus proxy routing.

use std::net::SocketAddr;
use std::time::Duration;

use piphone::phone::SipCommand;
use piphone::sip::{SipClient, SipEvent};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const REGISTRAR: &str = "registrar.invalid";

// Do not derive Debug: assertion failures must never dump authentication headers.
struct Request {
    text: String,
    peer: SocketAddr,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.text
            .split("\r\n")
            .skip(1)
            .take_while(|line| !line.is_empty())
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then_some(value.trim())
            })
    }

    fn required(&self, name: &str) -> &str {
        self.header(name).unwrap_or_else(|| panic!("missing SIP {name} header"))
    }

    fn cseq(&self) -> u32 {
        self.required("CSeq")
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    fn assert_domain(&self, method: &str, user: Option<&str>) {
        let mut parts = self.text.lines().next().unwrap().split_whitespace();
        assert_eq!(parts.next(), Some(method));
        let uri = parts.next().expect("request URI");
        let expected = match user {
            Some(user) => format!("sip:{user}@{REGISTRAR}"),
            None => format!("sip:{REGISTRAR}"),
        };
        assert!(
            uri == expected || uri == format!("{expected}:5060"),
            "registrar domain changed"
        );
        assert!(self.required("To").contains(REGISTRAR), "To lost registrar domain");
    }
}

async fn receive(socket: &UdpSocket, method: &str) -> Request {
    let mut buffer = [0; 65535];
    loop {
        let (length, peer) = socket.recv_from(&mut buffer).await.expect("receive loopback SIP");
        assert!(peer.ip().is_loopback(), "SIP escaped loopback");
        let text = String::from_utf8(buffer[..length].to_vec()).unwrap_or_else(|_| panic!("SIP is not UTF-8"));
        // A non-2xx INVITE challenge generates an ACK before the auth retry.
        if text.starts_with("ACK ") {
            continue;
        }
        assert!(text.starts_with(&format!("{method} ")), "unexpected SIP method");
        return Request { text, peer };
    }
}

async fn respond(socket: &UdpSocket, request: &Request, status: &str, extra: &str) {
    let mut response = format!("SIP/2.0 {status}\r\n");
    for name in ["Via", "From", "To", "Call-ID", "CSeq"] {
        let value = request.required(name);
        response.push_str(&format!("{name}: {value}"));
        if name == "To" && !value.contains(";tag=") {
            response.push_str(";tag=loopback-proxy");
        }
        response.push_str("\r\n");
    }
    response.push_str(extra);
    response.push_str("Content-Length: 0\r\n\r\n");
    socket
        .send_to(response.as_bytes(), request.peer)
        .await
        .expect("reply over loopback");
}

async fn challenged_retry(
    socket: &UdpSocket,
    first: &Request,
    method: &str,
    status: &str,
    challenge: &str,
    authorization: &str,
) -> Request {
    respond(socket, first, status, challenge).await;
    loop {
        let retry = receive(socket, method).await;
        assert_eq!(retry.peer, first.peer, "retry changed SIP socket");
        assert_eq!(retry.required("Call-ID"), first.required("Call-ID"));
        if retry.header(authorization).is_some() {
            assert!(retry.cseq() > first.cseq(), "auth retry must advance CSeq");
            assert!(
                retry.required(authorization).starts_with("Digest "),
                "missing Digest authentication",
            );
            return retry;
        }
        // Replay the same challenge for a UDP retransmission, not a new nonce.
        assert_eq!(retry.cseq(), first.cseq(), "unauthenticated new transaction");
        respond(socket, &retry, status, challenge).await;
    }
}

// Aborting on a failed assertion also prevents an orphaned endpoint task.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_and_invite_auth_retries_keep_proxy_and_registrar_domain() {
    timeout(Duration::from_secs(15), async {
        let proxy = UdpSocket::bind("127.0.0.1:0").await.expect("bind fake proxy");
        let proxy_addr = proxy.local_addr().unwrap().to_string();
        let reservation = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let bind_addr = reservation.local_addr().unwrap();
        drop(reservation);
        let client = SipClient::connect(
            REGISTRAR,
            &proxy_addr,
            "loopback-test-user",
            "dummy-test-password",
            bind_addr,
            None,
            "unused-test-audio-device",
            false,
        )
        .await
        .expect("connect with unresolvable registrar and explicit local proxy");
        let (commands, commands_rx) = mpsc::channel(4);
        let (events_tx, mut events) = mpsc::channel(32);
        let mut running = AbortOnDrop(tokio::spawn(client.run(commands_rx, events_tx)));

        let register = receive(&proxy, "REGISTER").await;
        register.assert_domain("REGISTER", None);
        assert!(register.header("Authorization").is_none(), "unexpected initial credentials");
        let registered = challenged_retry(
            &proxy,
            &register,
            "REGISTER",
            "401 Unauthorized",
            "WWW-Authenticate: Digest realm=\"loopback-registrar\", nonce=\"register-nonce\", algorithm=MD5, qop=\"auth\"\r\n",
            "Authorization",
        )
        .await;
        registered.assert_domain("REGISTER", None);
        assert!(registered.required("Authorization").contains("nonce=\"register-nonce\""), "registration used the wrong challenge");
        let contact = registered.required("Contact");
        respond(&proxy, &registered, "200 OK", &format!("Contact: {contact}\r\nExpires: 3600\r\n")).await;
        loop {
            match events.recv().await.expect("registration event stream closed") {
                SipEvent::RegistrationChanged { registered: true } => break,
                SipEvent::RegistrationChanged { registered: false } => {}
                _ => panic!("unexpected event before registration"),
            }
        }

        commands.send(SipCommand::Call { number: "12345".into(), host: REGISTRAR.into() }).await.unwrap();
        let invite = receive(&proxy, "INVITE").await;
        assert_eq!(invite.peer, register.peer, "INVITE bypassed registered SIP socket");
        invite.assert_domain("INVITE", Some("12345"));
        assert!(invite.header("Proxy-Authorization").is_none(), "unexpected initial proxy credentials");
        let authenticated = challenged_retry(
            &proxy,
            &invite,
            "INVITE",
            "407 Proxy Authentication Required",
            "Proxy-Authenticate: Digest realm=\"loopback-proxy\", nonce=\"invite-nonce\", algorithm=MD5, qop=\"auth\"\r\n",
            "Proxy-Authorization",
        )
        .await;
        authenticated.assert_domain("INVITE", Some("12345"));
        let authorization = authenticated.required("Proxy-Authorization");
        assert!(authorization.contains("nonce=\"invite-nonce\""), "INVITE used the wrong proxy challenge");
        assert!(
            authorization.contains("uri=\"sip:12345@registrar.invalid\"")
                || authorization.contains("uri=\"sip:12345@registrar.invalid:5060\""),
            "Digest URI lost registrar domain",
        );
        respond(&proxy, &authenticated, "180 Ringing", "").await;
        // A 407 is recoverable, not a phone-level CallEnded. Keep the call ringing
        // briefly so the event loop has a chance to surface an erroneous failure.
        assert!(
            timeout(Duration::from_millis(250), async {
                while let Some(event) = events.recv().await {
                    assert!(!matches!(event, SipEvent::CallEnded), "proxy auth retry failed");
                    assert!(!matches!(event, SipEvent::CallAnswered), "ringing call was answered");
                }
                panic!("SIP event stream closed while ringing");
            })
            .await
            .is_err(),
        );

        // No 200/SDP and no StartCallAudio command: this test never opens ALSA.
        respond(&proxy, &authenticated, "486 Busy Here", "").await;
        loop {
            match events.recv().await.expect("call event stream closed") {
                SipEvent::CallEnded => break,
                SipEvent::RegistrationChanged { .. } => {}
                _ => panic!("unexpected event after busy response"),
            }
        }
        commands.send(SipCommand::Shutdown).await.unwrap();
        let unregister = receive(&proxy, "REGISTER").await;
        assert_eq!(unregister.peer, register.peer);
        unregister.assert_domain("REGISTER", None);
        assert_eq!(unregister.required("Expires"), "0");
        respond(&proxy, &unregister, "200 OK", "Expires: 0\r\n").await;
        let (result, _) = (&mut running.0).await.expect("SIP task panicked");
        assert!(result.is_ok(), "SIP run failed");
    })
    .await
    .expect("local proxy SIP flow exceeded 15 seconds");
}
