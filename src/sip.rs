//! SIP telephony via `rvoip`, replacing the `linphonec` subprocess.
//!
//! The Python version spawned `linphonec`, wrote commands into its stdin and
//! scraped its stdout with regular expressions. Here the SIP stack is a normal
//! library dependency: an [`Endpoint`] is registered against the server,
//! incoming and outgoing calls arrive as typed events, and the audio path is
//! handed over as PCM frames instead of being bound to a sound card by ALSA
//! defaults.
//!
//! Everything the rest of the program needs arrives on a single event channel,
//! so the phone logic stays independent of the SIP library.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvoip::sip::{
    CallId, Endpoint, EndpointAudioFrame, EndpointCallId, EndpointControl, EndpointEvent,
    EndpointEvents, EndpointProfile, EndpointRegistrationStatus, EndpointSipTrace, HeaderName,
    RedactionDecision, SipTraceConfig, SipTraceDirection, TraceRedactor,
};

use crate::callaudio;
use crate::phone::SipCommand;
use crate::sync::lock;

/// G.711 in SIP runs at 8 kHz; frames are 20 ms.
pub const SAMPLE_RATE: u32 = 8_000;
pub const FRAME_SAMPLES: usize = 160;
pub const FRAME_MS: u64 = 20;

/// RTP port range. A fixed range keeps the firewall rules stable instead of
/// picking a random high port on every call.
const MEDIA_PORT_START: u16 = 30000;
const MEDIA_PORT_END: u16 = 30100;

/// The local address the OS would use to reach `host`.
///
/// Connecting a UDP socket sends nothing, but it makes the kernel pick the
/// outgoing interface and address, which is what has to appear in the SDP.
fn local_addr_for(host: &str) -> Option<std::net::IpAddr> {
    use std::net::UdpSocket;

    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect((host, 9)).ok()?; // discard port: nothing is sent
    let address = socket.local_addr().ok()?;
    Some(address.ip())
}

pub use rvoip::sip::EndpointCall;
pub use rvoip::sip::EndpointIncomingCall;

/// What the phone needs to know about SIP activity.
#[derive(Debug)]
pub enum SipEvent {
    /// An incoming call is ringing.
    ///
    /// The phone decides what happens and answers over `reply`: answer the call,
    /// or decline it for do-not-disturb or an unknown caller.
    IncomingCall {
        caller: String,
        reply: tokio::sync::mpsc::Sender<CallDecision>,
    },
    /// A call was answered and audio can flow.
    CallAnswered,
    /// A call ended for any reason.
    CallEnded,
    /// The registration state at the SIP server changed.
    RegistrationChanged {
        /// `true` once the endpoint is registered.
        registered: bool,
    },
}

/// The phone's decision about a ringing call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDecision {
    /// Accept the call and start audio.
    Answer,
    /// Reject the call.
    Decline,
}

/// Bridges call audio between the SIP stack and the sound card.
///
/// Implemented by the platform layer: on Raspberry Pi OS this is the USB sound
/// card, elsewhere it can be a no-op. Keeping it behind a trait means the phone
/// logic and the SIP logic can be tested without audio hardware.
pub trait AudioBridge: Send + Sync {
    /// Hand captured microphone samples to the caller.
    fn push_microphone(&self, samples: Vec<i16>);
    /// Take received samples for playback on the earpiece.
    fn take_speaker(&self) -> Option<Vec<i16>>;
    /// A notifier that fires when [`Self::take_speaker`] has something to give.
    ///
    /// The pump waits on this instead of looking for a frame in a loop, which
    /// would otherwise add up to a whole frame of delay to the caller's own
    /// voice. A bridge that never produces samples - the null one - leaves it
    /// out, and the pump falls back to waiting out the frame clock.
    fn arrivals(&self) -> Option<Arc<tokio::sync::Notify>> {
        None
    }
    /// Sample rate the bridge runs at.
    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }
    /// Give up whatever the bridge holds, now rather than on the last drop.
    ///
    /// Called when the call ends. A bridge that holds a sound card has to have
    /// released it by the time this returns, because the phone plays the dial
    /// tone on the very same card straight afterwards. Idempotent; bridges that
    /// hold nothing can leave it alone.
    fn stop(&self) {}
}

/// Errors surfaced by the SIP layer.
#[derive(Debug)]
pub struct SipError(pub String);

impl std::fmt::Display for SipError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SIP: {}", self.0)
    }
}

impl std::error::Error for SipError {}

/// Spell out an rvoip error.
///
/// The library redacts the detail behind a `TextDiagnostic` that reports only
/// the byte length, so every failure reads the same. Matching on the variant
/// hands back the real string, which is the only way to tell "no such session"
/// apart from "the state machine refused the transition".
fn explain(error: &rvoip::sip::SessionError) -> String {
    use rvoip::sip::SessionError as E;

    let detail = match error {
        E::SessionNotFound(m) => Some(m.as_str()),
        E::InvalidTransition(m) => Some(m.as_str()),
        E::DialogError(m) => Some(m.as_str()),
        E::MediaError(m) => Some(m.as_str()),
        _ => None,
    };

    match detail {
        Some(detail) => format!("{} [{}]", error, detail),
        None => error.to_string(),
    }
}

/// Split a caller identity such as `sip:+49891234@10.0.0.1` down to the number.
///
/// SIP headers carry the full URI; the whitelist is keyed by plain numbers and
/// the ringtone for a caller is looked up by the digits in its file name, so
/// only the user part is kept.
pub fn caller_number(from: &str) -> String {
    let mut uri = from.trim();

    // A From header usually carries a display name, as in
    // `"FRITZ!Fon C4" <sip:1234@host>`. The number is inside the angle brackets.
    if let (Some(start), Some(end)) = (uri.find('<'), uri.rfind('>')) {
        if start < end {
            uri = uri[start + 1..end].trim();
        }
    }

    let uri = uri
        .strip_prefix("sips:")
        .or_else(|| uri.strip_prefix("sip:"))
        .unwrap_or(uri);

    // URI parameters and headers trail the user part.
    let uri = uri.split([';', '?']).next().unwrap_or(uri);
    let user = uri.split('@').next().unwrap_or(uri);
    let user = user.split(':').next().unwrap_or(user);
    let bytes = user.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    // A caller identity is UTF-8; do not replace invalid encoded bytes with a
    // different identity. Malformed percent escapes are copied above as written.
    String::from_utf8(decoded).unwrap_or_else(|_| user.to_string())
}

/// Build a call target, adding the configured host when the number has none.
pub fn call_target(number: &str, host: &str) -> String {
    if number.starts_with("sip:") || number.starts_with("sips:") {
        return number.to_string();
    }
    format!("sip:{}@{}", number, host)
}

/// The outbound proxy as a route URI for rvoip, or `None` when none is set.
///
/// The name is resolved here, once, rather than left to rvoip, because rvoip
/// sends to the *first* address it finds and that is IPv6 whenever the proxy
/// has an AAAA record. The endpoint socket is IPv4, so the send fails with
/// `EAFNOSUPPORT` and not a single packet leaves. The resolver is rvoip's own,
/// so a name that only exists as `_sip._udp` SRV (no A record) still works.
///
/// `;lr` is required: without loose routing rvoip sends the INVITE to the
/// Request-URI instead of the proxy.
async fn proxy_route(proxy: &str, bind_addr: std::net::SocketAddr) -> Result<Option<String>, SipError> {
    let proxy = proxy.trim();
    if proxy.is_empty() {
        return Ok(None);
    }
    let unusable = || SipError(format!("Outbound-Proxy {} nicht auflösbar.", proxy));
    let uri: rvoip_sip_dialog::Uri = format!("sip:{proxy};transport=udp").parse().map_err(|_| unusable())?;
    let address = rvoip_sip_dialog::dialog::dialog_utils::resolve_uri_to_candidates(&uri)
        .await
        .into_iter()
        .map(|target| target.addr)
        .find(|address| address.is_ipv4() == bind_addr.is_ipv4())
        .ok_or_else(unusable)?;
    Ok(Some(format!("sip:{address};transport=udp;lr")))
}

/// How long a hangup on the way out may hold up the shutdown.
///
/// The BYE should leave before the process does, but a call that rvoip no
/// longer knows how to end (an answered call that never saw its ACK) must not
/// keep the phone from restarting.
const SHUTDOWN_HANGUP_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a hangup during normal operation may take before it is given up on.
///
/// The call is over for the phone at once, see [`SipClient::hangup`]; this only
/// bounds the task that tries to tell the other end.
const HANGUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the session looks again whether it can restart, see
/// [`SipClient::pump`].
const RESTART_CHECK: Duration = Duration::from_secs(1);

/// How many locally ended calls are remembered, see [`Shared::ended`].
const ENDED_CALLS_KEPT: usize = 8;

/// How a SIP session ended, when it ended without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// Asked to stop, or the event stream closed.
    Stopped,
    /// The registrar sees us under a different address than the one in our
    /// Contact. A new session has to be started with this address as its
    /// Contact, see [`SipClient::connect`].
    Readdress(SocketAddr),
}

/// The address the registrar saw a REGISTER come from, if the trace shows one.
///
/// rvoip learns this from `received`/`rport` in the top `Via` of a response
/// (RFC 3581), but only uses it for the Contact of the REGISTER itself. The
/// Contact of a call - the 200 OK on an incoming INVITE, an outgoing INVITE -
/// keeps the private address, the provider sends its ACK and BYE there, and
/// they never arrive. There is no public accessor for what rvoip learned, so
/// the same two parameters are read here from the SIP trace.
///
/// Only an inbound response to a REGISTER counts: that is the request whose
/// path through the NAT is also the path of an incoming call.
fn nat_address(trace: &EndpointSipTrace) -> Option<SocketAddr> {
    if trace.direction != SipTraceDirection::Inbound || !trace.start_line.starts_with("SIP/2.0 ") {
        return None;
    }
    nat_address_in(&trace.raw_message)
}

/// The `received`/`rport` pair of the top `Via` in a REGISTER response.
fn nat_address_in(message: &str) -> Option<SocketAddr> {
    let headers = || {
        message
            .lines()
            .skip(1)
            .map(|line| line.trim_end_matches('\r'))
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim(), value.trim()))
    };

    let register = headers().any(|(name, value)| {
        name.eq_ignore_ascii_case("cseq")
            && value.split_whitespace().nth(1).is_some_and(|m| m.eq_ignore_ascii_case("REGISTER"))
    });
    if !register {
        return None;
    }

    let (_, via) = headers().find(|(name, _)| name.eq_ignore_ascii_case("via") || name.eq_ignore_ascii_case("v"))?;
    // Several Via values can share one header line; the top one comes first.
    let top = via.split(',').next()?;
    let mut received = None;
    let mut rport = None;
    for parameter in top.split(';').skip(1) {
        let (key, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        match key.trim().to_ascii_lowercase().as_str() {
            "received" => received = value.trim().trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok(),
            "rport" => rport = value.trim().parse::<u16>().ok().filter(|port| *port != 0),
            _ => {}
        }
    }
    Some(SocketAddr::new(received?, rport?))
}

/// Trace policy that keeps exactly what [`nat_address`] reads.
///
/// rvoip's default policy redacts `Via`. Everything else - identities,
/// credentials, the SDP - is dropped, so a trace never carries more than the
/// two addresses a NAT already knows.
#[derive(Debug)]
struct ViaOnly;

impl TraceRedactor for ViaOnly {
    fn redact(&self, header: &HeaderName, _value: &str) -> RedactionDecision {
        match header {
            HeaderName::Via | HeaderName::CSeq => RedactionDecision::Keep,
            _ => RedactionDecision::Drop,
        }
    }
}

/// The state that the SIP loop, an incoming call's task and the audio pump all
/// act on the same call with.
///
/// These cannot be three sets of copies. The sound card in particular has to be
/// taken and given back through the *same* place, or the busy tone after a call
/// races the conversation it follows - see [`callaudio::CallAudio`]. One handle
/// behind them all says that plainly, and leaves the incoming-call task with
/// three fields instead of seven.
struct Shared {
    /// Handle of the call currently up, so it can be hung up on request.
    current_call: Mutex<Option<EndpointCall>>,
    /// Is a call currently up?
    call_active: AtomicBool,
    /// Who holds the sound card, so it can be given back when the call ends.
    call_audio: Arc<callaudio::CallAudio>,
    /// Whether the current call already has its bridge.
    ///
    /// An answered incoming call gets its bridge as part of answering, so the
    /// phone's go-ahead must not start a second one - the card is only good for
    /// one, and the loser of that race would take the audio away from the
    /// conversation that is already running on it.
    call_audio_started: AtomicBool,
    /// Calls this side ended itself, newest last, at most [`ENDED_CALLS_KEPT`].
    ///
    /// A local hangup tells the phone the call is over *at once*, because rvoip
    /// may take long to confirm it or never do (an answered call that never saw
    /// its ACK). rvoip's own `CallEnded`, `CallFailed` or `CallCancelled` for
    /// the same call still arrives later, and reporting it as well would play
    /// the busy tone twice - or tear down the call the phone placed in the
    /// meantime, since the phone's `CallEnded` names no call. The event loop
    /// removes the id when that late event shows up and drops the event.
    ended: Mutex<VecDeque<EndpointCallId>>,
    /// Incoming calls that are ringing or being answered.
    ///
    /// They are not `call_active` yet, but a session must not be replaced
    /// under them, see [`SipClient::pump`].
    ringing: AtomicUsize,
    /// ALSA device for call audio, opened per call rather than held open.
    audio_device: &'static str,
    verbose: bool,
}

impl Shared {
    /// Remember that this side ended `call`, see [`Shared::ended`].
    fn remember_ended(&self, call: EndpointCallId) {
        let mut ended = lock(&self.ended);
        if ended.len() == ENDED_CALLS_KEPT {
            ended.pop_front();
        }
        ended.push_back(call);
    }

    /// Whether this side already ended `call` - and report it only once.
    fn take_ended(&self, call: &EndpointCallId) -> bool {
        let mut ended = lock(&self.ended);
        match ended.iter().position(|id| id == call) {
            Some(index) => {
                ended.remove(index);
                true
            }
            None => false,
        }
    }
}

/// A running SIP endpoint.
pub struct SipClient {
    /// Command half of the endpoint. Cloneable, so every task can share it.
    control: EndpointControl,
    /// The peer's private event stream, kept from [`Endpoint::split`].
    ///
    /// This must *not* be re-derived from [`EndpointControl::events`]: that
    /// subscribes to the observational dispatcher, which delivers events
    /// without their session lifecycle handle. Incoming calls taken from an
    /// observation arrive unusable — `answer()` fails with "session not
    /// found". Only the stream from `split()` carries the handle.
    stream: EndpointEvents,
    shared: Arc<Shared>,
    /// Identifier of the outgoing call we placed, if any.
    ///
    /// The `CallAnswered` event carries an `EndpointCall` built from a handle
    /// captured when the event was mapped. That snapshot goes stale, and
    /// `audio()` then refuses it with "session not found". Wrapping the id
    /// again with [`Endpoint::wrap_call`] produces a handle from the current
    /// state, which is what the outgoing path has to use.
    outgoing_id: Mutex<Option<CallId>>,
    /// The address our Contact and SDP carry, which is what the learned public
    /// address is compared with.
    advertised: SocketAddr,
    /// A public address that differs from `advertised`, waiting for the call to
    /// end before the session is replaced by one that advertises it.
    readdress: Mutex<Option<SocketAddr>>,
}

impl SipClient {
    /// Build and register an endpoint for the given account.
    ///
    /// A failed registration is reported but not fatal: the phone stays up and
    /// retries, exactly as the original did by restarting `linphonec`.
    ///
    /// `hostname` is only used to work out which local address to advertise;
    /// binding is left to all interfaces so the phone works on any network.
    ///
    /// `public` is the address the registrar saw us under, learned by an earlier
    /// session (see [`SessionEnd::Readdress`]). Behind a NAT it has to be the
    /// advertised one: rvoip only uses it for the Contact of the REGISTER, so
    /// without it the Contact of every call carries the private address and the
    /// provider's ACK and BYE go nowhere.
    pub async fn connect(
        hostname: &str,
        proxy: &str,
        username: &str,
        password: &str,
        bind_addr: std::net::SocketAddr,
        public: Option<SocketAddr>,
        audio_device: &'static str,
        verbose: bool,
    ) -> Result<Self, SipError> {
        // SDP has to carry a routable address, so the endpoint is bound
        // everywhere but advertises the address the OS would use to reach the
        // server.
        let advertised = match public {
            Some(public) => public,
            None => local_addr_for(hostname)
                .map(|ip| std::net::SocketAddr::new(ip, bind_addr.port()))
                .unwrap_or(bind_addr),
        };

        if verbose {
            if public.is_some() {
                println!("SIP: hört auf {}, meldet die öffentliche Adresse {}", bind_addr, advertised);
            } else {
                println!("SIP: hört auf {}, meldet {}", bind_addr, advertised);
            }
        }

        let mut builder = Endpoint::builder()
            .name(username)
            .account(username)
            .password(password)
            .registrar(format!("sip:{}", hostname))
            .profile(EndpointProfile::LanPbx)
            .bind_addr(bind_addr)
            .advertised_addr(advertised)
            .media_ports(MEDIA_PORT_START, MEDIA_PORT_END)
            // The trace is only a way to read the Via of a response, so it is
            // cut down to that: no bodies, and `ViaOnly` for the headers.
            .sip_trace(SipTraceConfig { include_body: false, ..SipTraceConfig::enabled() })
            .configure(|config| config.trace_redaction = Some(Arc::new(ViaOnly)));
        if public.is_some() {
            // The dialog's own Contact, which the 200 OK to an INVITE uses; the
            // advertised address alone leaves it to be derived.
            builder = builder.contact_uri(format!("sip:{}@{}", username, advertised));
        }
        if let Some(route) = proxy_route(proxy, bind_addr).await? {
            // Registrar, callee and Digest URI keep `hostname`; only the next
            // hop changes.
            builder = builder.outbound_proxy(route);
        }
        let endpoint = builder
            .build()
            .await
            .map_err(|e| SipError(format!("Endpunkt nicht startbar: {}", explain(&e))))?;

        let (control, stream) = endpoint.split();

        Ok(SipClient {
            // Split rather than keep the endpoint whole: the stream half is the
            // only source of incoming calls that can actually be answered.
            control,
            stream,
            shared: Arc::new(Shared {
                current_call: Mutex::new(None),
                call_active: AtomicBool::new(false),
                call_audio: Arc::new(callaudio::CallAudio::default()),
                call_audio_started: AtomicBool::new(false),
                ended: Mutex::new(VecDeque::new()),
                ringing: AtomicUsize::new(0),
                audio_device,
                verbose,
            }),
            outgoing_id: Mutex::new(None),
            advertised,
            readdress: Mutex::new(None),
        })
    }

    /// Whether a call is currently up.
    pub fn call_active(&self) -> bool {
        self.shared.call_active.load(Ordering::SeqCst)
    }

    /// Place an outgoing call to a number.
    pub async fn call(&self, number: &str, host: &str) -> Result<(), SipError> {
        let target = call_target(number, host);
        if self.shared.verbose {
            match self.control.resolve_target(&target) {
                Ok(resolved) if resolved != target => {
                    println!("--> SIP: rufe {} an (normalisiert zu {})", target, resolved)
                }
                _ => println!("--> SIP: rufe {} an", target),
            }
        }

        // `invite` only assembles the request; `send` is what puts the INVITE on
        // the wire. Without the second call nothing is transmitted at all.
        let builder = self
            .control
            .invite(&target)
            .map_err(|e| SipError(format!("Anruf {} nicht möglich: {}", target, explain(&e))))?;
        let call_id = builder
            .send()
            .await
            .map_err(|e| SipError(format!("Anruf {} nicht möglich: {}", target, explain(&e))))?;

        *lock(&self.outgoing_id) = Some(call_id);
        self.shared.call_active.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Forget every trace of a finished call.
    ///
    /// The outgoing id is dropped too: it survives until the call is answered,
    /// and keeping it after the call is over would let a later hangup wrap a
    /// dead id.
    ///
    /// The sound card goes back as well, and it has to go back *here*: the
    /// caller of this function reports the end of the call to the phone right
    /// after, and the phone answers that by playing the busy tone - on the very
    /// card the conversation was using. Waiting for the audio pump to notice on
    /// its own would be a race that the tone loses, and a silent earpiece is
    /// exactly what a busy tone is for. This blocks for at most the length of
    /// one audio buffer while the ALSA threads let go.
    fn forget_call(&self) {
        let shared = &self.shared;
        *lock(&shared.current_call) = None;
        *lock(&self.outgoing_id) = None;
        shared.call_active.store(false, Ordering::SeqCst);
        shared.call_audio_started.store(false, Ordering::SeqCst);
        shared.call_audio.release();
    }

    /// Remember a call as the current one, without touching the sound card.
    ///
    /// For a call we placed, the handle is rebuilt from the stored id; for an
    /// answered incoming call the one from `answer()` is authoritative already.
    fn remember_call(&self, call: &EndpointCall) {
        let handle = match lock(&self.outgoing_id).take() {
            Some(id) => self.control.wrap_call(id),
            None => call.clone(),
        };

        *lock(&self.shared.current_call) = Some(handle);
        self.shared.call_active.store(true, Ordering::SeqCst);
    }

    /// Open the sound card for the call that is up.
    ///
    /// The phone asks for this with [`SipCommand::StartCallAudio`] once it has
    /// freed the earpiece, because the tone and the conversation want the same
    /// card: opening it here, the moment the call is answered, would race the
    /// ringback tone that is still playing and hand the conversation a device
    /// that is busy. Ignored if the call is already over, or if a bridge is
    /// running already.
    fn start_call_audio(&self) {
        let shared = &self.shared;
        if shared.call_audio_started.swap(true, Ordering::SeqCst) {
            return;
        }

        let call = lock(&shared.current_call).clone();
        let Some(call) = call else {
            // The call ended before the phone got round to opening the card.
            shared.call_audio_started.store(false, Ordering::SeqCst);
            return;
        };

        callaudio::start(call, shared.audio_device, shared.verbose, shared.call_audio.clone());
    }

    /// End the current call on this side, and report it to the phone.
    ///
    /// The call is over for the phone *now*, whatever rvoip makes of the BYE: a
    /// call that was answered but never saw its ACK (the provider cannot reach
    /// a private Contact) cannot be hung up, and waiting for it left
    /// `call_active` set and the handset dead until the service restarted.
    /// The call goes into [`Shared::ended`], so rvoip's late end event for it
    /// is not reported a second time.
    ///
    /// Returns the call to send the BYE for, if there was one. `events` is
    /// `None` on the way out, when nobody is left to tell.
    async fn end_call(&self, events: Option<&tokio::sync::mpsc::Sender<SipEvent>>) -> Option<EndpointCall> {
        let shared = &self.shared;
        let answered = lock(&shared.current_call).take();

        // A call that is still ringing has no answered handle yet, but it still
        // has to be cancelled: without this the other end keeps ringing long
        // after the handset goes back on the cradle.
        let call = match answered {
            Some(call) => Some(call),
            None => lock(&self.outgoing_id).take().map(|id| self.control.wrap_call(id)),
        };

        if let Some(call) = &call {
            shared.remember_ended(call.id());
        }
        if call.is_some() || shared.call_active.load(Ordering::SeqCst) {
            self.forget_call();
            if let Some(events) = events {
                let _ = events.send(SipEvent::CallEnded).await;
            }
        }
        call
    }

    /// End the current call, if there is one.
    ///
    /// The BYE (or CANCEL) is sent from a task of its own, so a call rvoip
    /// cannot end does not hold up the loop.
    async fn hangup(&self, events: &tokio::sync::mpsc::Sender<SipEvent>) {
        let Some(call) = self.end_call(Some(events)).await else { return };
        let verbose = self.shared.verbose;
        tokio::spawn(async move { send_hangup(call, HANGUP_TIMEOUT, verbose).await });
    }

    /// Run the endpoint until it is asked to shut down.
    ///
    /// One loop handles both directions: commands from the phone (call, hang up)
    /// and events from the SIP stack. Everything the phone needs to learn leaves
    /// through `events`.
    /// The command channel is handed back with the result, so the caller can
    /// reuse it for the next session after a reconnect.
    ///
    /// [`SessionEnd::Readdress`] asks the caller to start a new session with the
    /// address it names; the registration of this one is gone by then.
    pub async fn run(
        mut self,
        mut commands: tokio::sync::mpsc::Receiver<SipCommand>,
        events: tokio::sync::mpsc::Sender<SipEvent>,
    ) -> (Result<SessionEnd, SipError>, tokio::sync::mpsc::Receiver<SipCommand>) {
        let outcome = self.pump(&mut commands, &events).await;
        (outcome, commands)
    }

    /// The event/command loop.
    async fn pump(
        &mut self,
        commands: &mut tokio::sync::mpsc::Receiver<SipCommand>,
        events: &tokio::sync::mpsc::Sender<SipEvent>,
    ) -> Result<SessionEnd, SipError> {
        // The event stream is the peer's own control stream, not an
        // observational copy: incoming calls need their lifecycle handle to be
        // answerable. It exists before registering, because the registration
        // state change arrives as an event and registering first would emit it
        // to nobody.
        match self.control.register().await {
            Ok(_) => {
                if self.shared.verbose {
                    println!("<-- SIP: REGISTER gesendet");
                }
            }
            Err(e) => println!("SIP-Registrierung fehlgeschlagen: {}", explain(&e)),
        }

        // Replacing the session cannot wait for the first thing that happens: a
        // call that is up, or ringing, would be dropped. It is looked for again
        // after every event and every `RESTART_CHECK`, because the end of a
        // declined call is not always an event.
        let mut recheck = tokio::time::interval(RESTART_CHECK);
        let mut stopped = false;
        loop {
            tokio::select! {
                // Phone -> SIP
                command = commands.recv() => {
                    let Some(command) = command else { stopped = true; break };
                    if !self.handle_command(command, events).await {
                        stopped = true;
                        break; // shutdown requested
                    }
                }

                // SIP -> phone
                event = self.stream.next() => {
                    match event {
                        Ok(Some(event)) => self.handle_event(event, events).await,
                        Ok(None) => { stopped = true; break }
                        Err(e) => return Err(SipError(e.to_string())),
                    }
                }

                _ = recheck.tick() => {}
            }

            let idle = !self.call_active() && self.shared.ringing.load(Ordering::SeqCst) == 0;
            if idle && lock(&self.readdress).is_some() {
                break;
            }
        }

        // The BYE has to leave before the registration goes, but a call rvoip
        // cannot end must not hold up a restart.
        if let Some(call) = self.end_call(None).await {
            send_hangup(call, SHUTDOWN_HANGUP_TIMEOUT, self.shared.verbose).await;
        }
        // Unregistering lets the provider drop the private binding; a session
        // that replaces this one registers again.
        let _ = self.control.unregister().await;
        // The next session binds the same port. Dropping the endpoint does not
        // stop rvoip's tasks, and they hold the socket, so it is shut down here.
        if let Err(e) = self.control.shutdown().await {
            if self.shared.verbose {
                println!("SIP: Endpunkt nicht sauber beendet: {}", explain(&e));
            }
        }

        // An explicit stop wins over a pending address: it comes with the
        // network going away, and an address from there is of no use.
        let readdress = if stopped { None } else { *lock(&self.readdress) };
        Ok(match readdress {
            Some(address) => SessionEnd::Readdress(address),
            None => SessionEnd::Stopped,
        })
    }

    /// Carry out one command from the phone.
    ///
    /// Returns `false` when the session should end.
    async fn handle_command(
        &self,
        command: SipCommand,
        events: &tokio::sync::mpsc::Sender<SipEvent>,
    ) -> bool {
        match command {
            SipCommand::Call { number, host } => {
                if let Err(e) = self.call(&number, &host).await {
                    println!("{}", e);
                    // A failed call still ends, so the phone can play busy tone.
                    self.forget_call();
                    let _ = events.send(SipEvent::CallEnded).await;
                }
            }
            SipCommand::StartCallAudio => self.start_call_audio(),
            SipCommand::Hangup => self.hangup(events).await,
            SipCommand::Shutdown => return false,
        }
        true
    }

    /// Forward one event from the SIP stack.
    async fn handle_event(&self, event: EndpointEvent, events: &tokio::sync::mpsc::Sender<SipEvent>) {
        match event {
            EndpointEvent::IncomingCall(incoming) => {
                // Each ringing call gets its own task. Answering waits on a
                // human, and the SIP loop has to stay free to see the caller
                // hang up while the handset is still on the cradle.
                tokio::spawn(IncomingCall { incoming, events: events.clone(), shared: self.shared.clone() }.serve());
            }
            EndpointEvent::CallAnswered { call, .. } => {
                if self.shared.verbose {
                    println!("<-- SIP: Anruf angenommen, Gespräch läuft");
                }
                // Only remembered here: the phone opens the sound card once it
                // has freed the earpiece, so the two do not fight over it.
                self.remember_call(&call);
                let _ = events.send(SipEvent::CallAnswered).await;
            }
            EndpointEvent::CallProgress { status_code, reason, has_sdp, .. } => {
                if self.shared.verbose {
                    println!("<-- SIP: Anruf im Aufbau, {} {} (SDP: {})", status_code, reason, has_sdp);
                }
            }
            EndpointEvent::CallFailed { call_id, status_code, reason } => {
                if self.already_ended(&call_id) {
                    return;
                }
                println!("SIP: Anruf fehlgeschlagen: {} {}", status_code, reason);
                self.forget_call();
                let _ = events.send(SipEvent::CallEnded).await;
            }
            EndpointEvent::CallEnded { call_id, reason } => {
                if self.already_ended(&call_id) {
                    return;
                }
                if self.shared.verbose {
                    println!("<-- SIP: Anruf beendet ({})", reason);
                }
                self.forget_call();
                let _ = events.send(SipEvent::CallEnded).await;
            }
            EndpointEvent::RegistrationChanged(info) => {
                let registered = matches!(info.status, EndpointRegistrationStatus::Registered);
                if self.shared.verbose {
                    println!("<-- SIP: Registrierung {:?}", info.status);
                }
                let _ = events.send(SipEvent::RegistrationChanged { registered }).await;
            }
            EndpointEvent::CallCancelled { call_id } => {
                if self.already_ended(&call_id) {
                    return;
                }
                if self.shared.verbose {
                    println!("<-- SIP: Anruf vom Anrufer abgebrochen");
                }
                self.forget_call();
                let _ = events.send(SipEvent::CallEnded).await;
            }
            EndpointEvent::SipTrace(trace) => {
                if let Some(address) = nat_address(&trace) {
                    if address != self.advertised {
                        let mut pending = lock(&self.readdress);
                        if *pending != Some(address) {
                            println!("SIP: öffentliche Adresse {} erkannt, starte mit dieser neu.", address);
                            *pending = Some(address);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Whether this end event belongs to a call this side ended already.
    ///
    /// See [`Shared::ended`]: the phone has been told, so the event is dropped.
    fn already_ended(&self, call: &EndpointCallId) -> bool {
        let ended = self.shared.take_ended(call);
        if ended && self.shared.verbose {
            println!("<-- SIP: Ende des selbst beendeten Anrufs bestätigt");
        }
        ended
    }
}

/// Send the BYE or CANCEL for a call that is over on this side already.
///
/// Bounded, because rvoip may never finish ending a call in the `Answering`
/// state: the future is simply dropped when the time is up.
async fn send_hangup(call: EndpointCall, limit: Duration, verbose: bool) {
    match tokio::time::timeout(limit, call.hangup()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            if verbose {
                println!("SIP: Auflegen fehlgeschlagen: {}", e);
            }
        }
        Err(_) => {
            if verbose {
                println!("SIP: Auflegen nach {} s abgebrochen, keine Antwort.", limit.as_secs());
            }
        }
    }
}

/// One incoming call, carried from the ringing state to an answer or a refusal.
///
/// This is its own task rather than a branch of the SIP loop because the
/// decision belongs to the handset: the loop would otherwise sit idle for as
/// long as the call rings and miss the caller hanging up in the meantime.
struct IncomingCall {
    incoming: EndpointIncomingCall,
    events: tokio::sync::mpsc::Sender<SipEvent>,
    shared: Arc<Shared>,
}

/// Takes an incoming call off [`Shared::ringing`] on every way out of `serve`.
struct RingingGuard(Arc<Shared>);

impl Drop for RingingGuard {
    fn drop(&mut self) {
        self.0.ringing.fetch_sub(1, Ordering::SeqCst);
    }
}

impl IncomingCall {
    async fn serve(self) {
        let IncomingCall { incoming, events, shared } = self;

        // Counted until the decision is carried out, see `Shared::ringing`.
        shared.ringing.fetch_add(1, Ordering::SeqCst);
        let _ringing = RingingGuard(shared.clone());

        let caller = caller_number(incoming.from());
        if shared.verbose {
            println!("<-- SIP: eingehender Anruf von {}", caller);
        }

        // Hand the decision to the phone, which rings and answers on the hook switch.
        let (reply_tx, mut reply_rx) = tokio::sync::mpsc::channel(1);
        if events
            .send(SipEvent::IncomingCall { caller, reply: reply_tx })
            .await
            .is_err()
        {
            let _ = incoming.busy().await;
            return;
        }

        match reply_rx.recv().await {
            Some(CallDecision::Answer) => match incoming.answer().await {
                Ok(call) => {
                    // An answered incoming call already carries the exact session
                    // handle, so it needs no rebuilding the way an outgoing one does.
                    *lock(&shared.current_call) =
                        Some(call.clone());
                    shared.call_active.store(true, Ordering::SeqCst);
                    // Unlike the outgoing path the bridge can start right here:
                    // the phone stopped the earpiece before it let us answer, so
                    // the card is already free.
                    shared.call_audio_started.store(true, Ordering::SeqCst);
                    callaudio::start(
                        call,
                        shared.audio_device,
                        shared.verbose,
                        shared.call_audio.clone(),
                    );
                }
                Err(e) => {
                    println!("SIP: Annahme fehlgeschlagen: {}", explain(&e));
                    shared.call_active.store(false, Ordering::SeqCst);
                    let _ = events.send(SipEvent::CallEnded).await;
                }
            },
            Some(CallDecision::Decline) | None => {
                let _ = incoming.busy().await;
            }
        }
    }
}

/// Pump audio frames between the SIP stack and the sound card.
///
/// Shared by the answer path and the outgoing path so both behave identically.
///
/// `card` gets the bridge released when the stream ends. That is the backstop:
/// the end of a call normally arrives as an event, and [`SipClient::forget_call`]
/// releases the card before the phone hears about it. This covers the calls
/// that end without such an event.
pub async fn pump_audio(
    sender: rvoip::sip::EndpointAudioSender,
    mut receiver: rvoip::sip::EndpointAudioReceiver,
    bridge: Arc<dyn AudioBridge>,
    card: Arc<callaudio::CallAudio>,
    verbose: bool,
) {
    let rate = bridge.sample_rate();
    let sender_bridge = bridge.clone();
    let arrivals = sender_bridge.arrivals();

    // Outgoing direction: microphone -> RTP
    let sender_task = tokio::spawn(async move {
        let mut timestamp = 0u32;
        loop {
            match sender_bridge.take_speaker() {
                Some(samples) if !samples.is_empty() => {
                    // The frame goes out with exactly these samples - the 8 kHz
                    // helper only labels the rate, it does not pad - so the RTP
                    // clock has to advance by what was really sent. Advancing by
                    // the nominal frame size instead would let the clock drift
                    // against the payload whenever the card hands back a short
                    // frame, which it does whenever a read wakes early.
                    let sent = samples.len() as u32;
                    let frame = if rate == SAMPLE_RATE {
                        EndpointAudioFrame::pcmu_sized_mono_8khz(samples, timestamp)
                    } else {
                        EndpointAudioFrame::new(samples, rate, 1, timestamp)
                    };
                    if sender.send(frame).await.is_err() {
                        return;
                    }
                    timestamp = timestamp.wrapping_add(sent);
                }
                // Nothing to send yet. Waiting out a whole frame here would add
                // that frame to every frame that arrives just after this look, so
                // a bridge that can be woken is waited for instead. The timeout is
                // only the safety net for a call that ends on an empty buffer.
                _ => match &arrivals {
                    Some(arrived) => {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(FRAME_MS),
                            arrived.notified(),
                        )
                        .await;
                    }
                    None => tokio::time::sleep(Duration::from_millis(FRAME_MS)).await,
                },
            }
        }
    });

    // Incoming direction: RTP -> earpiece
    while let Some(frame) = receiver.recv().await {
        bridge.push_microphone(frame.samples);
    }

    if verbose {
        println!("SIP: Audio-Übertragung beendet.");
    }
    sender_task.abort();

    // The call is over, so the card has to be free again before the phone plays
    // anything else in the earpiece. Waiting for it here rather than on the
    // last drop of the bridge keeps that promise: the sender task still holds a
    // reference for a moment after the abort.
    card.release();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_plain_number() {
        assert_eq!(caller_number("sip:08912345@10.0.0.1"), "08912345");
        assert_eq!(caller_number("sip:+49891234@fritz.box"), "+49891234");
        assert_eq!(caller_number("sips:12345@secure.host"), "12345");
    }

    #[test]
    fn strips_uri_parameters_and_ports() {
        assert_eq!(caller_number("sip:1234@host;transport=tcp"), "1234");
        assert_eq!(caller_number("sip:1234@host:5060"), "1234");
    }

    #[test]
    fn decodes_percent_encoded_user_after_extracting_it() {
        assert_eq!(caller_number("sip:%2B49891234@host"), "+49891234");
        assert_eq!(caller_number("sip:%2b49891234@host;tag=abc"), "+49891234");
        assert_eq!(caller_number("\"Caller\" <sip:%2B49891234@host>;tag=abc"), "+49891234");
        assert_eq!(caller_number("sip:%2B49%38%39%31%32%33%34@host"), "+49891234");
        assert_eq!(caller_number("sip:a%40b%3Bc%3Ad%3Fe@host"), "a@b;c:d?e");
        assert_eq!(caller_number("sip:%252B123@host"), "%2B123");
        assert_eq!(caller_number("sip:+123@host"), "+123");
        assert_eq!(caller_number("sip:%C3%A4@host"), "ä");
    }

    #[test]
    fn preserves_invalid_percent_encoding() {
        for user in ["123%", "123%2", "123%GG", "123%2G", "123%FF"] {
            assert_eq!(caller_number(&format!("sip:{user}@host")), user);
        }
        assert_eq!(caller_number("sip:%2B123%GG@host"), "+123%GG");
    }

    #[test]
    fn reads_the_number_out_of_a_display_name() {
        // What the SIP stack actually hands over for a real caller.
        assert_eq!(caller_number("\"FRITZ!Fon C4\" <sip:1234@fritz.box>"), "1234");
        assert_eq!(caller_number("Wohnzimmer <sip:+49891234@fritz.box>"), "+49891234");
        assert_eq!(caller_number("<sip:1234@host>"), "1234");
        assert_eq!(caller_number("\"Nur ein Name\" <sip:1234@host;tag=abc>"), "1234");
    }

    #[test]
    fn builds_call_target() {
        assert_eq!(call_target("08912345", "10.0.0.1"), "sip:08912345@10.0.0.1");
        assert_eq!(call_target("sip:already@host", "other"), "sip:already@host");
    }

    #[tokio::test]
    async fn proxy_route_pins_one_address_of_the_endpoint_family() {
        let v4 = "0.0.0.0:5060".parse().unwrap();
        assert_eq!(proxy_route("", v4).await.unwrap(), None);
        assert_eq!(proxy_route("  ", v4).await.unwrap(), None);
        assert_eq!(proxy_route("10.0.0.2", v4).await.unwrap().unwrap(), "sip:10.0.0.2:5060;transport=udp;lr");
        assert_eq!(proxy_route(" 10.0.0.2:5070 ", v4).await.unwrap().unwrap(), "sip:10.0.0.2:5070;transport=udp;lr");
        assert_eq!(proxy_route("localhost:5070", v4).await.unwrap().unwrap(), "sip:127.0.0.1:5070;transport=udp;lr");
        // An IPv6 proxy cannot be reached from the IPv4 socket: refused, not sent into the void.
        assert!(proxy_route("[::1]", v4).await.is_err());
    }

    /// A REGISTER response as the trace shows it after `ViaOnly`.
    fn register_response(via: &str) -> String {
        format!("SIP/2.0 200 OK\r\n{via}\r\nCSeq: 2 REGISTER\r\n\r\n")
    }

    const VIA: &str = "Via: SIP/2.0/UDP 192.168.1.69:5060;branch=z9hG4bK1;received=80.88.23.78;rport=5060";

    #[test]
    fn learns_the_address_from_a_register_response() {
        assert_eq!(nat_address_in(&register_response(VIA)), Some("80.88.23.78:5060".parse().unwrap()));
    }

    #[test]
    fn takes_the_port_from_rport() {
        let via = "Via: SIP/2.0/UDP 192.168.1.69:5060;branch=z9hG4bK1;received=80.88.23.78;rport=34567";
        assert_eq!(nat_address_in(&register_response(via)), Some("80.88.23.78:34567".parse().unwrap()));
    }

    #[test]
    fn needs_both_received_and_a_numeric_rport() {
        let no_received = "Via: SIP/2.0/UDP 192.168.1.69:5060;branch=z9hG4bK1;rport=5060";
        assert_eq!(nat_address_in(&register_response(no_received)), None);
        // `rport` without a value is the request form: the server has not filled it in.
        let empty_rport = "Via: SIP/2.0/UDP 192.168.1.69:5060;branch=z9hG4bK1;received=80.88.23.78;rport";
        assert_eq!(nat_address_in(&register_response(empty_rport)), None);
        let zero_rport = "Via: SIP/2.0/UDP 192.168.1.69:5060;received=80.88.23.78;rport=0";
        assert_eq!(nat_address_in(&register_response(zero_rport)), None);
        let bad_received = "Via: SIP/2.0/UDP 192.168.1.69:5060;received=not-an-ip;rport=5060";
        assert_eq!(nat_address_in(&register_response(bad_received)), None);
    }

    #[test]
    fn only_a_register_response_counts() {
        let invite = format!("SIP/2.0 200 OK\r\n{VIA}\r\nCSeq: 2 INVITE\r\n\r\n");
        assert_eq!(nat_address_in(&invite), None);
        let no_cseq = format!("SIP/2.0 200 OK\r\n{VIA}\r\n\r\n");
        assert_eq!(nat_address_in(&no_cseq), None);
    }

    #[test]
    fn reads_compact_and_lowercase_headers() {
        let compact = "SIP/2.0 200 OK\r\nv: SIP/2.0/UDP 192.168.1.69:5060;received=80.88.23.78;rport=5061\r\nCSeq: 2 REGISTER\r\n\r\n";
        assert_eq!(nat_address_in(compact), Some("80.88.23.78:5061".parse().unwrap()));
        let lower = "SIP/2.0 200 OK\r\nvia: SIP/2.0/UDP 192.168.1.69:5060;Received=80.88.23.78;RPORT=5062\r\ncseq: 2 register\r\n\r\n";
        assert_eq!(nat_address_in(lower), Some("80.88.23.78:5062".parse().unwrap()));
    }

    #[test]
    fn the_top_via_decides() {
        let via = "Via: SIP/2.0/UDP 192.168.1.69:5060;received=80.88.23.78;rport=5060, SIP/2.0/UDP 10.0.0.1:5060;received=1.2.3.4;rport=1";
        assert_eq!(nat_address_in(&register_response(via)), Some("80.88.23.78:5060".parse().unwrap()));
    }

    #[test]
    fn reads_plain_line_feeds_and_stops_at_the_body() {
        let message = format!("SIP/2.0 200 OK\n{VIA}\nCSeq: 2 REGISTER\n\nVia: SIP/2.0/UDP x;received=1.2.3.4;rport=1\n");
        assert_eq!(nat_address_in(&message), Some("80.88.23.78:5060".parse().unwrap()));
        // A Via that only appears after the blank line is body, not header.
        let body_only = "SIP/2.0 200 OK\r\nCSeq: 2 REGISTER\r\n\r\nVia: SIP/2.0/UDP x;received=1.2.3.4;rport=1\r\n";
        assert_eq!(nat_address_in(body_only), None);
    }

    fn trace(direction: SipTraceDirection, start_line: &str, raw: &str) -> EndpointSipTrace {
        EndpointSipTrace {
            direction,
            transport: "UDP".into(),
            local_addr: "192.168.1.69:5060".into(),
            remote_addr: "80.88.23.1:5060".into(),
            timestamp_unix_millis: 0,
            start_line: start_line.into(),
            sip_call_id: None,
            session_id: None,
            raw_message: raw.into(),
            original_len: raw.len(),
            truncated: false,
            redacted: true,
        }
    }

    #[test]
    fn only_inbound_responses_are_read_from_a_trace() {
        let raw = register_response(VIA);
        let expected = Some("80.88.23.78:5060".parse().unwrap());
        assert_eq!(nat_address(&trace(SipTraceDirection::Inbound, "SIP/2.0 200 <redacted-reason>", &raw)), expected);
        assert_eq!(nat_address(&trace(SipTraceDirection::Outbound, "SIP/2.0 200 OK", &raw)), None);
        assert_eq!(nat_address(&trace(SipTraceDirection::Inbound, "REGISTER sip:host SIP/2.0", &raw)), None);
    }

    #[test]
    fn the_trace_keeps_via_and_cseq_and_nothing_else() {
        let policy = ViaOnly;
        let decision = |header: HeaderName, value: &str| policy.redact(&header, value);
        assert!(matches!(decision(HeaderName::Via, "SIP/2.0/UDP 1.2.3.4"), RedactionDecision::Keep));
        assert!(matches!(decision(HeaderName::CSeq, "2 REGISTER"), RedactionDecision::Keep));
        for header in [HeaderName::From, HeaderName::To, HeaderName::Contact, HeaderName::Authorization] {
            assert!(matches!(decision(header, "secret"), RedactionDecision::Drop));
        }
    }
}
