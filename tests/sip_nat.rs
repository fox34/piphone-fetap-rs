//! Loopback-only coverage for a phone behind a NAT: the address the registrar saw
//! has to reach the Contact of a call, and a hangup has to end the call locally
//! whatever rvoip makes of the ACK. Everything stays on 127.0.0.1.

use std::net::SocketAddr;
use std::time::Duration;

use piphone::phone::SipCommand;
use piphone::sip::{CallDecision, SessionEnd, SipClient, SipError, SipEvent};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const REGISTRAR: &str = "registrar.invalid";
const USER: &str = "nat-test-user";
const PUBLIC: &str = "203.0.113.7:40000";

// Do not derive Debug: assertion failures must never dump authentication headers.
/// Any datagram: a request or a response.
struct Message {
    text: String,
    peer: SocketAddr,
}

impl Message {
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

    fn start_line(&self) -> &str {
        self.text.lines().next().unwrap_or("")
    }

    fn is_request(&self, method: &str) -> bool {
        self.start_line().starts_with(&format!("{method} "))
    }

    /// The status code, if this is a response.
    fn status(&self) -> Option<u16> {
        let rest = self.start_line().strip_prefix("SIP/2.0 ")?;
        rest.split_whitespace().next()?.parse().ok()
    }

    fn body(&self) -> &str {
        self.text.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or("")
    }
}

async fn receive(socket: &UdpSocket) -> Message {
    let mut buffer = [0; 65535];
    let (length, peer) = socket.recv_from(&mut buffer).await.expect("receive loopback SIP");
    assert!(peer.ip().is_loopback(), "SIP escaped loopback");
    let text = String::from_utf8(buffer[..length].to_vec()).unwrap_or_else(|_| panic!("SIP is not UTF-8"));
    Message { text, peer }
}

/// The next datagram that is `method`; everything else (ACK, retransmissions) is skipped.
async fn receive_request(socket: &UdpSocket, method: &str) -> Message {
    loop {
        let message = receive(socket).await;
        if message.is_request(method) {
            return message;
        }
    }
}

/// `Via` as a registrar behind a NAT answers it: `received` and a numeric `rport`.
fn nat_via(via: &str, address: &str) -> String {
    let (ip, port) = address.rsplit_once(':').unwrap();
    let mut parts: Vec<&str> = via
        .split(';')
        .filter(|part| {
            let key = part.split('=').next().unwrap().trim().to_ascii_lowercase();
            key != "rport" && key != "received"
        })
        .collect();
    let received = format!("received={ip}");
    let rport = format!("rport={port}");
    parts.push(&received);
    parts.push(&rport);
    parts.join(";")
}

async fn respond_via(socket: &UdpSocket, request: &Message, status: &str, extra: &str, nat: Option<&str>) {
    let mut response = format!("SIP/2.0 {status}\r\n");
    for name in ["Via", "From", "To", "Call-ID", "CSeq"] {
        let mut value = request.required(name).to_string();
        if name == "Via" {
            if let Some(address) = nat {
                value = nat_via(&value, address);
            }
        }
        response.push_str(&format!("{name}: {value}"));
        if name == "To" && !value.contains(";tag=") {
            response.push_str(";tag=loopback-nat");
        }
        response.push_str("\r\n");
    }
    response.push_str(extra);
    response.push_str("Content-Length: 0\r\n\r\n");
    socket.send_to(response.as_bytes(), request.peer).await.expect("reply over loopback");
}

async fn respond(socket: &UdpSocket, request: &Message, status: &str, extra: &str) {
    respond_via(socket, request, status, extra, None).await;
}

/// Answer a REGISTER with 200 OK, echoing Contact and Expires as a registrar does.
async fn accept_register(socket: &UdpSocket, request: &Message, nat: Option<&str>) {
    let contact = request.required("Contact");
    let expires = request.header("Expires").unwrap_or("3600");
    respond_via(socket, request, "200 OK", &format!("Contact: {contact}\r\nExpires: {expires}\r\n"), nat).await;
}

// Aborting on a failed assertion also prevents an orphaned endpoint task.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type Run = AbortOnDrop<(Result<SessionEnd, SipError>, mpsc::Receiver<SipCommand>)>;

struct Session {
    run: Run,
    commands: mpsc::Sender<SipCommand>,
    events: mpsc::Receiver<SipEvent>,
}

async fn reserve_port() -> SocketAddr {
    let reservation = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let bind_addr = reservation.local_addr().unwrap();
    drop(reservation);
    bind_addr
}

async fn connect(server: &UdpSocket, bind_addr: SocketAddr, public: Option<SocketAddr>) -> Session {
    let client = SipClient::connect(
        REGISTRAR,
        &server.local_addr().unwrap().to_string(),
        USER,
        "dummy-test-password",
        bind_addr,
        public,
        "unused-test-audio-device",
        false,
    )
    .await
    .expect("connect to the fake registrar");
    let (commands, commands_rx) = mpsc::channel(4);
    let (events_tx, events) = mpsc::channel(32);
    let run = AbortOnDrop(tokio::spawn(client.run(commands_rx, events_tx)));
    Session { run, commands, events }
}

/// Register as a registrar without NAT would, and wait until the phone says so.
async fn register(server: &UdpSocket, session: &mut Session, nat: Option<&str>) -> Message {
    let register = receive_request(server, "REGISTER").await;
    accept_register(server, &register, nat).await;
    loop {
        match session.events.recv().await.expect("event stream closed during registration") {
            SipEvent::RegistrationChanged { registered: true } => return register,
            SipEvent::RegistrationChanged { registered: false } => {}
            _ => panic!("unexpected event before registration"),
        }
    }
}

/// Keep the fake server answering until the session's `run` is over.
///
/// REGISTERs (refresh, unregister) and BYEs get 200 OK; everything else, like a
/// retransmitted 200 OK, is ignored.
async fn serve_until_done(server: &UdpSocket, run: &mut Run, nat: Option<&str>) -> Result<SessionEnd, SipError> {
    loop {
        tokio::select! {
            joined = &mut run.0 => return joined.expect("SIP task panicked").0,
            message = receive(server) => {
                if message.is_request("REGISTER") {
                    accept_register(server, &message, nat).await;
                } else if message.is_request("BYE") {
                    respond(server, &message, "200 OK", "").await;
                }
            }
        }
    }
}

const SDP: &str = "v=0\r\no=caller 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio 40002 RTP/AVP 0\r\na=rtpmap:0 PCMU/8000\r\na=sendrecv\r\n";

/// An INVITE from the fake server to the phone's address.
async fn invite(server: &UdpSocket, client: SocketAddr, tag: &str) -> String {
    let local = server.local_addr().unwrap();
    let call_id = format!("nat-call-{tag}@127.0.0.1");
    let message = format!(
        "INVITE sip:{USER}@{client} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {local};branch=z9hG4bKnat{tag};rport\r\n\
         From: <sip:caller@{REGISTRAR}>;tag=caller{tag}\r\n\
         To: <sip:{USER}@{REGISTRAR}>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:caller@{local}>\r\n\
         Max-Forwards: 70\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{SDP}",
        SDP.len(),
    );
    server.send_to(message.as_bytes(), client).await.unwrap();
    call_id
}

/// Wait for the ringing call and answer it.
async fn answer(session: &mut Session) {
    loop {
        match session.events.recv().await.expect("event stream closed while ringing") {
            SipEvent::IncomingCall { reply, .. } => {
                reply.send(CallDecision::Answer).await.unwrap();
                return;
            }
            SipEvent::RegistrationChanged { .. } => {}
            _ => panic!("unexpected event while waiting for the incoming call"),
        }
    }
}

/// The 200 OK to the INVITE, skipping 100 and 180.
async fn final_response(server: &UdpSocket) -> Message {
    loop {
        let message = receive(server).await;
        match message.status() {
            Some(200) if message.required("CSeq").contains("INVITE") => return message,
            Some(code) if code >= 300 => panic!("INVITE refused with {code}"),
            _ => {}
        }
    }
}

async fn ack(server: &UdpSocket, ok: &Message, tag: &str) {
    let local = server.local_addr().unwrap();
    let contact = ok.required("Contact");
    let uri = contact.trim_start_matches('<').split('>').next().unwrap();
    let message = format!(
        "ACK {uri} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {local};branch=z9hG4bKnatack{tag};rport\r\n\
         From: {}\r\n\
         To: {}\r\n\
         Call-ID: {}\r\n\
         CSeq: 1 ACK\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        ok.required("From"),
        ok.required("To"),
        ok.required("Call-ID"),
    );
    // The ACK goes where the phone listens, not to the (invented) public Contact.
    server.send_to(message.as_bytes(), ok.peer).await.unwrap();
}

/// The next `CallEnded`, ignoring the registration chatter around it.
async fn next_call_ended(events: &mut mpsc::Receiver<SipEvent>) {
    loop {
        match events.recv().await.expect("event stream closed waiting for CallEnded") {
            SipEvent::CallEnded => return,
            SipEvent::RegistrationChanged { .. } | SipEvent::CallAnswered => {}
            _ => panic!("unexpected event while waiting for CallEnded"),
        }
    }
}

/// Fail if a second `CallEnded` arrives within `window`.
async fn no_second_call_ended(events: &mut mpsc::Receiver<SipEvent>, window: Duration) {
    let _ = timeout(window, async {
        while let Some(event) = events.recv().await {
            assert!(!matches!(event, SipEvent::CallEnded), "CallEnded was reported twice");
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn learns_public_address_and_readvertises_it() {
    timeout(Duration::from_secs(15), async {
        let server = UdpSocket::bind("127.0.0.1:0").await.expect("bind fake registrar");
        let bind_addr = reserve_port().await;
        let public: SocketAddr = PUBLIC.parse().unwrap();

        // Session 1: the registrar reports a public address; the session ends with it.
        let mut first = connect(&server, bind_addr, None).await;
        let end = serve_until_done(&server, &mut first.run, Some(PUBLIC)).await;
        assert_eq!(end.expect("first session failed"), SessionEnd::Readdress(public));
        drop(first);

        // Session 2: same port (it was released), advertising the public address.
        let mut second = connect(&server, bind_addr, Some(public)).await;
        let register = register(&server, &mut second, Some(PUBLIC)).await;
        assert!(register.required("Contact").contains(PUBLIC), "REGISTER Contact is not the public address");
        let client = register.peer;

        let call = invite(&server, client, "a").await;
        answer(&mut second).await;
        let ok = final_response(&server).await;
        assert_eq!(ok.required("Call-ID"), call);
        let contact = ok.required("Contact");
        assert!(contact.contains(PUBLIC), "200 OK Contact is not the public address: {contact}");
        assert!(!contact.contains("127.0.0.1"), "200 OK Contact leaked the private address: {contact}");
        let sdp = ok.body();
        if sdp.is_empty() {
            println!("NOTE: 200 OK carries no SDP body");
        } else {
            let line = sdp.lines().find(|line| line.starts_with("c=")).unwrap_or("");
            println!("SDP connection line: {line}");
            assert!(line.contains("203.0.113.7"), "SDP c= line is not the public address: {line}");
        }

        ack(&server, &ok, "a").await;
        sleep(Duration::from_millis(300)).await;
        second.commands.send(SipCommand::Hangup).await.unwrap();
        timeout(Duration::from_secs(1), next_call_ended(&mut second.events))
            .await
            .expect("no CallEnded after Hangup");
        let bye = timeout(Duration::from_secs(2), receive_request(&server, "BYE"))
            .await
            .expect("no BYE reached the fake server");
        respond(&server, &bye, "200 OK", "").await;
        no_second_call_ended(&mut second.events, Duration::from_millis(500)).await;

        second.commands.send(SipCommand::Shutdown).await.unwrap();
        let end = serve_until_done(&server, &mut second.run, None).await;
        assert_eq!(end.expect("second session failed"), SessionEnd::Stopped);
    })
    .await
    .expect("NAT flow exceeded 15 seconds");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hangup_without_ack_ends_the_call_locally() {
    timeout(Duration::from_secs(15), async {
        let server = UdpSocket::bind("127.0.0.1:0").await.expect("bind fake registrar");
        let bind_addr = reserve_port().await;

        let mut session = connect(&server, bind_addr, None).await;
        let register = register(&server, &mut session, None).await;

        invite(&server, register.peer, "b").await;
        answer(&mut session).await;
        let _ok = final_response(&server).await;
        // The ACK never comes. Give the phone time to finish `answer()`.
        sleep(Duration::from_millis(300)).await;

        session.commands.send(SipCommand::Hangup).await.unwrap();
        timeout(Duration::from_secs(1), next_call_ended(&mut session.events))
            .await
            .expect("Hangup without ACK did not end the call locally");

        // Retransmitted 200 OKs and a BYE are ignored here, but must not end the call twice.
        let drain = async {
            loop {
                let message = receive(&server).await;
                if message.is_request("BYE") {
                    respond(&server, &message, "200 OK", "").await;
                }
            }
        };
        tokio::select! {
            _ = drain => unreachable!(),
            _ = no_second_call_ended(&mut session.events, Duration::from_secs(1)) => {}
        }

        session.commands.send(SipCommand::Shutdown).await.unwrap();
        let end = serve_until_done(&server, &mut session.run, None).await;
        assert_eq!(end.expect("session failed"), SessionEnd::Stopped);
    })
    .await
    .expect("hangup-without-ACK flow exceeded 15 seconds");
}
