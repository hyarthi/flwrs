//! `audit`: the conformance cases. Each case starts the plugin afresh against
//! the fake hub and checks one part of the plugin protocol (`docs/protocol.md`).

use crate::hub::{Conn, Fixture, decode};
use crate::payload::sample_payload;
use crate::stimulus::{Stimulus, StimulusCtx};
use crate::target::Target;
use flwrs_plugin::plugin::frame::{PROTOCOL_VERSION, encode_frame, header};
use flwrs_plugin::schema::protocol::{
    Ack, Credit, Event, Exit, HubAddress, Nack, Ping, Pong, Redirect, Shutdown, SlotClaim,
    SlotRange, SlotRelease, SlotReleased, capability::Enum as Capability,
    msg_code::Enum as MsgCode, plugin_type::Enum as PluginType,
};
use flwrs_plugin::schema::rules;
use prost::Message;
use std::collections::HashMap;
use std::time::Duration;

/// How a case, test or step went.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "status", content = "reason", rename_all = "lowercase")]
pub enum Outcome {
    Pass,
    Fail(String),
    /// Doesn't apply to this plugin, or couldn't be observed.
    Skip(String),
}

#[derive(Debug, Clone)]
pub struct CaseResult {
    pub name: &'static str,
    /// What the case checks, in a few words.
    pub checks: &'static str,
    pub outcome: Outcome,
}

/// The cases, in order: (name, what it checks).
pub const CASES: &[(&str, &str)] = &[
    (
        "handshake",
        "Initialize first, with the right id, token, type, version, protocol range and schemas",
    ),
    (
        "waits-for-acceptance",
        "no data, acks or pings before InitializeResponse",
    ),
    (
        "answers-ping",
        "PING is answered with PONG and the same nonce",
    ),
    (
        "data-events",
        "events flow by the rules: seq numbers, credit, acks, input_seq",
    ),
    (
        "shuts-down",
        "SHUTDOWN is answered with EXIT, then the process exits",
    ),
    (
        "stops-when-rejected",
        "SHUTDOWN instead of InitializeResponse: exits, no reconnect",
    ),
    (
        "reconnects",
        "after a dropped connection: reconnects with the same Initialize",
    ),
    (
        "closes-on-violation",
        "a frame with an unknown framing version closes the connection",
    ),
    (
        "credit-bytes",
        "with CREDIT_BYTES: no event at a byte balance of 0 or less; one event may overdraw a positive balance (passes for plugins without it)",
    ),
    (
        "follows-redirect",
        "a plugin offering REDIRECT follows a redirect over its hubs with the same Initialize, then comes back (passes for plugins without it)",
    ),
    (
        "live-feed",
        "a plugin offering LIVE_FEED sends none while the hub hasn't enabled it",
    ),
    (
        "reservations",
        "a plugin offering RESERVATIONS sends no RESERVE / RELEASE while the hub hasn't enabled it",
    ),
    (
        "event-log",
        "with EVENT_LOG: pages in order, done, refusals, follow until cancelled",
    ),
    (
        "state",
        "a node keeping its state on the server offers STATE; a plugin sends no state request while the hub hasn't enabled it",
    ),
    (
        "tracing",
        "with TRACING: valid spans, in the event's trace; none while the hub hasn't enabled it (passes for plugins without it)",
    ),
    (
        "blob-ref",
        "with BLOB_REF: an event sent as a blob is read through the hub and answered (ACK, or a NACK after reading it); passes for plugins without it, and for sources",
    ),
    (
        "slots",
        "with SLOTS: a release of claimed slots is answered with SLOT_RELEASED and its request id (passes for plugins without it)",
    ),
];

/// A conformance run against one plugin.
///
/// ```rust,ignore
/// let results = Audit::new(target).run().await;
/// println!("{}", report(&results));
/// ```
pub struct Audit {
    target: Target,
    only: Vec<String>,
    stimulus: Option<Box<dyn Stimulus>>,
    port: u16,
}

impl Audit {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            only: vec![],
            stimulus: None,
            port: 0,
        }
    }

    /// Runs only these cases (empty: all).
    pub fn only(mut self, cases: &[String]) -> Self {
        self.only = cases.to_vec();
        self
    }

    /// Fired once in `data-events`, after the plugin is accepted: for sources
    /// that only emit when something outside happens.
    pub fn stimulus(mut self, stimulus: impl Stimulus + 'static) -> Self {
        self.stimulus = Some(Box::new(stimulus));
        self
    }

    /// The port a stimulus gets in its context (`${port}`).
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Runs the cases in order.
    pub async fn run(mut self) -> Vec<CaseResult> {
        let mut results = vec![];
        for (name, checks) in CASES {
            if !self.only.is_empty() && !self.only.iter().any(|o| o == name) {
                continue;
            }
            let outcome = match self.case(name).await {
                Ok(outcome) => outcome,
                Err(failure) => Outcome::Fail(failure),
            };
            results.push(CaseResult {
                name,
                checks,
                outcome,
            });
        }
        results
    }

    async fn case(&mut self, name: &str) -> CaseResultInner {
        let mut fixture = Fixture::start(&self.target).await?;
        let outcome = match name {
            "handshake" => handshake(&mut fixture).await,
            "waits-for-acceptance" => waits_for_acceptance(&mut fixture).await,
            "answers-ping" => answers_ping(&mut fixture).await,
            "data-events" => data_events(&mut fixture, self.stimulus.as_mut(), self.port).await,
            "shuts-down" => shuts_down(&mut fixture).await,
            "stops-when-rejected" => stops_when_rejected(&mut fixture).await,
            "reconnects" => reconnects(&mut fixture).await,
            "closes-on-violation" => closes_on_violation(&mut fixture).await,
            "credit-bytes" => credit_bytes(&mut fixture, self.stimulus.as_mut(), self.port).await,
            "follows-redirect" => follows_redirect(&mut fixture).await,
            "live-feed" => live_feed(&mut fixture).await,
            "reservations" => reservations(&mut fixture).await,
            "event-log" => crate::audit_event_log::event_log(&mut fixture).await,
            "state" => state(&mut fixture).await,
            "slots" => slots(&mut fixture).await,
            "blob-ref" => blob_ref(&mut fixture).await,
            "tracing" => tracing(&mut fixture).await,
            other => Err(format!("unknown case {other}")),
        };
        fixture.stop().await;
        outcome
    }
}

pub(crate) type CaseResultInner = Result<Outcome, String>;

// --- the cases ---

/// With `BLOB_REF`: a consumer gets an event as a blob, reads it through the
/// hub (`BLOB_READ`) and answers it: an ACK (with `ACKS`), a transform's
/// outputs tied to it, or a NACK once it has read it (its contents may not
/// suit the plugin).
async fn tracing(f: &mut Fixture) -> CaseResultInner {
    f.tracing = true;
    // Without the capability, a traced event is an event like any other
    // (reading a SPANS there is an error).
    let (mut conn, init, _) = f.accepted_as(&[], false).await?;
    if !init.capabilities.contains(&(Capability::Tracing as i32)) {
        return Ok(Outcome::Pass);
    }
    let sample = sample_payload(&f.target.in_schema.clone().unwrap_or_default());
    let consumes = f.target.consumes();
    if consumes {
        conn.writer
            .send_event(sample.clone(), "audit-untraced", 1)
            .await?;
    }
    read_for(&mut conn, Duration::from_secs(1)).await?;
    conn.writer.close().await;
    drop(conn);

    let (mut conn, _, negotiated) = f.accepted().await?;
    if negotiated.credits {
        conn.writer
            .send(&Credit {
                events: 10,
                bytes: 0,
            })
            .await?;
    }
    if consumes {
        conn.writer.send_event(sample, "audit-traced", 1).await?;
    }
    read_for(&mut conn, Duration::from_secs(2)).await?;
    // A consumer's spans are about the event it got.
    let trace = crate::hub::TRACE.to_be_bytes();
    if f.target.in_schema.is_some()
        && !f.target.produces()
        && let Some(span) = f.spans.lock().iter().find(|s| s.trace_id != trace)
    {
        return Err(format!(
            "the span {:?} isn't in the trace of the event it got",
            span.name
        ));
    }
    Ok(Outcome::Pass)
}

/// Reads what the plugin sends for a while; it must stay connected.
async fn read_for(conn: &mut Conn, wait: Duration) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, conn.reader.read()).await {
            Err(_) => return Ok(()),
            Ok(Err(e)) => return Err(e),
            Ok(Ok(None)) => return Err("the plugin closed the connection".into()),
            Ok(Ok(Some(_))) => {}
        }
    }
}

async fn blob_ref(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, init, negotiated) = f.accepted().await?;
    if !init.capabilities.contains(&(Capability::BlobRef as i32)) || !f.target.consumes() {
        return Ok(Outcome::Pass);
    }
    if negotiated.credits {
        conn.writer
            .send(&Credit {
                events: 10,
                bytes: 0,
            })
            .await?;
    }
    let schema = f.target.in_schema.clone().unwrap_or_default();
    let seq = conn
        .writer
        .send_blob_event(sample_payload(&schema), "audit-blob", &f.blobs)
        .await?;
    let reads = || f.blobs.lock().reads;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let frame = match conn.reader.next(left).await {
            Err(_) => break,
            Ok(None) => return Err("the plugin closed the connection".into()),
            Ok(Some(frame)) => frame,
        };
        match frame.code() {
            MsgCode::Ack => {
                let ack = crate::hub::decode::<Ack>(&frame)?;
                if ack.seqs.contains(&seq) {
                    if reads() == 0 {
                        return Err("acked the blob event without reading its blob".into());
                    }
                    return Ok(Outcome::Pass);
                }
            }
            MsgCode::Nack => {
                let nack = crate::hub::decode::<Nack>(&frame)?;
                if nack.seq == seq {
                    // Refusing what's in it is fine (the sample payload may
                    // not suit the plugin); refusing it unread isn't.
                    if reads() == 0 {
                        return Err(format!(
                            "refused the blob event without reading its blob: {}",
                            nack.reason
                        ));
                    }
                    return Ok(Outcome::Pass);
                }
            }
            _ => {}
        }
    }
    if reads() == 0 {
        return Err("never read the blob of an event sent as one".into());
    }
    if negotiated.acks {
        return Err("no answer to the blob event within 5 s".into());
    }
    Ok(Outcome::Pass)
}

/// With `SLOTS`: the hub claims slots, then releases some; the plugin lets
/// them go and answers with the release's request id (no other answer).
async fn slots(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, init, _) = f.accepted_with(&[Capability::Slots]).await?;
    if !init.capabilities.contains(&(Capability::Slots as i32)) {
        return Ok(Outcome::Pass);
    }
    conn.writer
        .send(&SlotClaim {
            slots: 4,
            ranges: vec![SlotRange { from: 0, to: 4 }],
            epoch: 1,
            key: vec![],
            ..Default::default()
        })
        .await?;
    conn.writer
        .send(&SlotRelease {
            request_id: 7,
            ranges: vec![SlotRange { from: 0, to: 2 }],
        })
        .await?;
    let until = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        let frame = match conn.reader.next(left).await {
            Err(_) => return Err("no SLOT_RELEASED within 10 s of a SLOT_RELEASE".into()),
            Ok(None) => return Err("the plugin closed the connection".into()),
            Ok(Some(frame)) => frame,
        };
        if frame.code() != MsgCode::SlotReleased {
            continue;
        }
        let released: SlotReleased = frame.decode().map_err(|e| e.to_string())?;
        return if released.request_id == 7 {
            Ok(Outcome::Pass)
        } else {
            Err(format!(
                "SLOT_RELEASED answered request {}, not 7",
                released.request_id
            ))
        };
    }
}

async fn handshake(f: &mut Fixture) -> CaseResultInner {
    let (_, init) = f.handshake().await?;
    let mut problems = vec![];
    if init.instance_id != f.target.instance_id() {
        problems.push(format!(
            "instance_id {:?}, expected {:?} (from --id{})",
            init.instance_id,
            f.target.instance_id(),
            if f.target.remote.is_some() {
                ", or [remote] id"
            } else {
                ""
            }
        ));
    }
    if init.token != f.token {
        problems.push(if f.target.remote.is_some() {
            "token isn't the one it was given (${token} / FLWRS_TOKEN, or [remote] token)"
                .to_string()
        } else {
            "token isn't FLWRS_TOKEN".to_string()
        });
    }
    if init.plugin_type != f.target.plugin_type as i32 {
        problems.push(format!(
            "plugin_type {}, the manifest says {}",
            init.plugin_type,
            f.target.plugin_type.as_str_name()
        ));
    }
    if init.plugin_version != f.target.version {
        problems.push(format!(
            "plugin_version {:?}, the manifest says {:?}",
            init.plugin_version, f.target.version
        ));
    }
    if !(init.min_protocol_version..=init.max_protocol_version).contains(&PROTOCOL_VERSION) {
        problems.push(format!(
            "protocol versions {}..{} don't include {PROTOCOL_VERSION}",
            init.min_protocol_version, init.max_protocol_version
        ));
    }
    for (side, manifest, declared, needed) in [
        (
            "in",
            &f.target.in_schema,
            &init.in_schema,
            f.target.consumes(),
        ),
        (
            "out",
            &f.target.out_schema,
            &init.out_schema,
            f.target.produces(),
        ),
    ] {
        match (needed, manifest, declared) {
            (false, _, _) => {}
            (true, _, None) => problems.push(format!("{side}_schema is missing")),
            (true, manifest, Some(declared)) => {
                problems.extend(
                    rules::check_well_formed(declared)
                        .into_iter()
                        .map(|p| format!("{side}_schema: {p}")),
                );
                if let Some(manifest) = manifest {
                    problems.extend(
                        rules::diff(manifest, declared)
                            .into_iter()
                            .map(|d| format!("{side}_schema.{d}")),
                    );
                }
            }
        }
    }
    if problems.is_empty() {
        Ok(Outcome::Pass)
    } else {
        Err(problems.join("; "))
    }
}

async fn waits_for_acceptance(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, _) = f.handshake().await?;
    match conn.reader.next(Duration::from_millis(700)).await {
        Err(_) => Ok(Outcome::Pass),
        Ok(None) => {
            Err("the plugin closed the connection while waiting for InitializeResponse".into())
        }
        Ok(Some(frame)) if frame.code() == MsgCode::Exit => Ok(Outcome::Pass),
        Ok(Some(frame)) => Err(format!("sent {:?} before InitializeResponse", frame.code())),
    }
}

async fn answers_ping(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, _, negotiated) = f.accepted().await?;
    if negotiated.credits {
        // A source shouldn't be blocked from answering by having no credit.
        conn.writer
            .send(&Credit {
                events: 0,
                bytes: 0,
            })
            .await?;
    }
    conn.writer.send(&Ping { nonce: 4242 }).await?;
    let produces = f.target.produces();
    let pong = async {
        loop {
            let frame = conn
                .reader
                .read_next()
                .await
                .map_err(|_| "no PONG within 3 s".to_string())?
                .ok_or("the plugin closed the connection")?;
            match frame.code() {
                MsgCode::Pong => {
                    let pong: Pong = decode(&frame)?;
                    return if pong.nonce == 4242 {
                        Ok(Outcome::Pass)
                    } else {
                        Err(format!("PONG with nonce {}, expected 4242", pong.nonce))
                    };
                }
                MsgCode::Event if produces => continue, // a source's events
                other => return Err(format!("unexpected {other:?} while waiting for PONG")),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(3), pong)
        .await
        .unwrap_or_else(|_| Err("no PONG within 3 s".into()))
}

/// Credit given back for a source's first events (beyond the initial 3):
/// then it has used it all.
const MORE_CREDIT: u64 = 2;
/// How long to watch a source with no credit left, for events beyond it.
const OVERRUN_WATCH: Duration = Duration::from_millis(300);
/// How long a stimulated source may be quiet after its first events.
const STIMULUS_QUIET: Duration = Duration::from_millis(500);

async fn data_events(
    f: &mut Fixture,
    stimulus: Option<&mut Box<dyn Stimulus>>,
    port: u16,
) -> CaseResultInner {
    let (mut conn, _, negotiated) = f.accepted().await?;
    if stimulus.is_some() {
        conn.settled().await?;
    }
    // Like a hub: an initial grant, and a credit back for each event routed.
    let mut granted: u64 = if negotiated.credits { 3 } else { u64::MAX };
    if negotiated.credits {
        conn.writer
            .send(&Credit {
                events: 3,
                bytes: 0,
            })
            .await?;
    }
    let mut problems = vec![];
    let stimulated = stimulus.is_some();
    if let Some(stimulus) = stimulus {
        let ctx = StimulusCtx {
            iteration: 0,
            intended: std::time::Instant::now(),
            launch_args: f.target.launch_args.clone(),
            port,
        };
        if let Err(e) = stimulus.fire(ctx).await {
            problems.push(format!("the stimulus failed: {e}"));
        }
    }
    let mut sent: Vec<u64> = vec![];
    if f.target.consumes() {
        let schema = f.target.in_schema.clone().unwrap_or_default();
        let window = if negotiated.acks {
            negotiated.max_unacked.min(5)
        } else {
            5
        };
        for n in 0..window as usize {
            sent.push(
                conn.writer
                    .send_event(sample_payload(&schema), &format!("audit-{n}"), 1)
                    .await?,
            );
        }
    }
    // Watch for up to 5 s: outputs (producers), acks (consumers with ACKS).
    // It ends sooner once there's nothing left to see: every input answered
    // (a transform's acks come after its outputs), or a source's credit used
    // up and a short while more to catch it sending beyond it.
    let mut outputs = 0u64;
    let mut next_output_seq = 1u64;
    let mut answered: HashMap<u64, bool> = HashMap::new();
    let mut watch = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut left = watch.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        // A source driven by a stimulus emits what it causes, promptly: once
        // it has, a quiet spell ends the watch.
        if stimulated && !f.target.consumes() && outputs > 0 {
            left = left.min(STIMULUS_QUIET);
        }
        let frame = match conn.reader.next(left).await {
            Err(_) => break,
            Ok(None) => {
                problems.push("the plugin closed the connection".to_string());
                break;
            }
            Ok(Some(frame)) => frame,
        };
        match frame.code() {
            MsgCode::Event if f.target.produces() => {
                outputs += 1;
                if frame.header.seq != next_output_seq {
                    problems.push(format!(
                        "event seq {}, expected {next_output_seq}",
                        frame.header.seq
                    ));
                }
                next_output_seq = frame.header.seq + 1;
                if outputs > granted {
                    problems.push(format!("sent {outputs} events with {granted} credit"));
                }
                if negotiated.credits && outputs <= MORE_CREDIT {
                    conn.writer
                        .send(&Credit {
                            events: 1,
                            bytes: 0,
                        })
                        .await?;
                    granted += 1;
                }
                if frame.header.flags != 0 {
                    problems.push("an event with flags set".to_string());
                }
                let input = frame.header.input_seq;
                if input != 0
                    && (f.target.plugin_type != PluginType::Transform || !sent.contains(&input))
                {
                    problems.push(format!("input_seq {input} isn't an input it got"));
                }
                if decode::<Event>(&frame).is_err() {
                    problems.push("an undecodable event".to_string());
                }
            }
            MsgCode::Ack if negotiated.acks && f.target.consumes() => {
                let ack: Ack = decode(&frame)?;
                for seq in &sent {
                    if *seq <= ack.up_to || ack.seqs.contains(seq) {
                        answered.entry(*seq).or_insert(true);
                    }
                }
            }
            MsgCode::Nack if negotiated.acks && f.target.consumes() => {
                let nack: Nack = decode(&frame)?;
                answered.insert(nack.seq, false);
            }
            MsgCode::Exit => {
                problems.push(format!("sent Exit: {:?}", decode::<Exit>(&frame)?.message));
                break;
            }
            other => problems.push(format!("unexpected {other:?}")),
        }
        if f.target.consumes() && negotiated.acks && answered.len() == sent.len() {
            break;
        }
        if !f.target.consumes() {
            if negotiated.credits && outputs >= granted && outputs > MORE_CREDIT {
                watch = watch.min(tokio::time::Instant::now() + OVERRUN_WATCH);
            } else if !negotiated.credits && outputs >= 5 {
                break;
            }
        }
    }
    if negotiated.acks && f.target.consumes() {
        let missing: Vec<u64> = sent
            .iter()
            .copied()
            .filter(|s| !answered.contains_key(s))
            .collect();
        if !missing.is_empty() {
            problems.push(format!("events never acked or nacked: {missing:?}"));
        }
    }
    if !problems.is_empty() {
        return Err(problems.join("; "));
    }
    if f.target.plugin_type == PluginType::Source && outputs == 0 {
        return Ok(Outcome::Skip(
            "the source emitted nothing within 5 s (give it a stimulus if it waits for the outside world)".into(),
        ));
    }
    Ok(Outcome::Pass)
}

/// With `CREDIT_BYTES`: the byte balance as the plugin should keep it. No
/// bytes first (nothing may go), then one byte (one event, overdrawing it),
/// then plenty.
async fn credit_bytes(
    f: &mut Fixture,
    stimulus: Option<&mut Box<dyn Stimulus>>,
    port: u16,
) -> CaseResultInner {
    let (mut conn, init, negotiated) = f.accepted_with(&[Capability::CreditBytes]).await?;
    let offered = init
        .capabilities
        .contains(&(Capability::CreditBytes as i32));
    if !offered || !negotiated.credits {
        return Ok(Outcome::Pass); // nothing to break
    }
    if stimulus.is_some() {
        conn.settled().await?;
    }
    // Plenty of event credit: only bytes hold it back.
    conn.writer
        .send(&Credit {
            events: 1000,
            bytes: 0,
        })
        .await?;
    if let Some(stimulus) = stimulus {
        let ctx = StimulusCtx {
            iteration: 0,
            intended: std::time::Instant::now(),
            launch_args: f.target.launch_args.clone(),
            port,
        };
        stimulus
            .fire(ctx)
            .await
            .map_err(|e| format!("the stimulus failed: {e}"))?;
    }
    if f.target.consumes() {
        let schema = f.target.in_schema.clone().unwrap_or_default();
        let window = if negotiated.acks {
            negotiated.max_unacked.min(5)
        } else {
            5
        };
        for n in 0..window as usize {
            conn.writer
                .send_event(sample_payload(&schema), &format!("audit-{n}"), 1)
                .await?;
        }
    }
    let mut balance: i128 = 0;
    let mut events = 0u64;
    // Reads frames for `wait`, checking each event against the balance;
    // returns early once the balance is spent, after a short spell more.
    let watch = async |conn: &mut crate::hub::Conn,
                       balance: &mut i128,
                       events: &mut u64,
                       wait: Duration|
           -> Result<(), String> {
        let mut until = tokio::time::Instant::now() + wait;
        loop {
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            let frame = match conn.reader.next(left).await {
                Err(_) => return Ok(()),
                Ok(None) => return Err("the plugin closed the connection".into()),
                Ok(Some(frame)) => frame,
            };
            if frame.code() != MsgCode::Event {
                continue;
            }
            if *balance <= 0 {
                return Err(format!(
                    "sent an event of {} bytes with a byte balance of {balance}",
                    frame.body.len()
                ));
            }
            *events += 1;
            *balance -= frame.body.len() as i128;
            if *balance <= 0 {
                until = until.min(tokio::time::Instant::now() + OVERRUN_WATCH);
            }
        }
    };
    // No bytes: nothing may go.
    watch(&mut conn, &mut balance, &mut events, OVERRUN_WATCH).await?;
    // One byte: one event, overdrawing it.
    conn.writer
        .send(&Credit {
            events: 0,
            bytes: 1,
        })
        .await?;
    balance += 1;
    watch(&mut conn, &mut balance, &mut events, Duration::from_secs(3)).await?;
    if events == 0 && f.target.plugin_type == PluginType::Source {
        return Ok(Outcome::Skip(
            "the plugin emitted nothing within 3 s (give it a stimulus if it waits for the outside world)".into(),
        ));
    }
    if events == 0 {
        // A transform may refuse the sample inputs: nothing to break.
        return Ok(Outcome::Pass);
    }
    // Plenty: whatever it has goes, still within the balance.
    let plenty: i128 = 64 << 20;
    conn.writer
        .send(&Credit {
            events: 0,
            bytes: (plenty - balance) as u64,
        })
        .await?;
    balance = plenty;
    watch(&mut conn, &mut balance, &mut events, OVERRUN_WATCH).await?;
    Ok(Outcome::Pass)
}

async fn shuts_down(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, _, _) = f.accepted().await?;
    conn.writer
        .send(&Shutdown {
            reason: "trellis audit".into(),
            ..Default::default()
        })
        .await?;
    let exit = async {
        loop {
            match conn.reader.read_next().await {
                Err(_) => return Err("no EXIT within 10 s of SHUTDOWN".to_string()),
                Ok(None) => return Err("closed the connection without EXIT".into()),
                Ok(Some(frame)) if frame.code() == MsgCode::Exit => {
                    return decode::<Exit>(&frame).map(|_| ());
                }
                Ok(Some(_)) => {} // in-flight events, acks
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), exit)
        .await
        .unwrap_or_else(|_| Err("no EXIT within 10 s of SHUTDOWN".into()))?;
    // A remote plugin's process isn't ours to watch: its connection closes.
    if f.target.launched_remotely() {
        return conn
            .reader
            .closed(Duration::from_secs(10))
            .await
            .map(|_| Outcome::Pass)
            .map_err(|e| format!("after EXIT: {e}"));
    }
    if f.exits(Duration::from_secs(10)).await {
        Ok(Outcome::Pass)
    } else {
        Err("sent EXIT but didn't exit within 10 s".into())
    }
}

async fn stops_when_rejected(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, _) = f.handshake().await?;
    conn.writer
        .send(&Shutdown {
            reason: "rejected by trellis audit".into(),
            ..Default::default()
        })
        .await?;
    let _ = conn.reader.closed(Duration::from_secs(10)).await;
    if !f.exits(Duration::from_secs(10)).await {
        return Err("didn't exit within 10 s of being rejected".into());
    }
    match tokio::time::timeout(Duration::from_secs(2), f.listener.accept()).await {
        Err(_) => Ok(Outcome::Pass),
        Ok(_) => Err("reconnected after being rejected".into()),
    }
}

async fn reconnects(f: &mut Fixture) -> CaseResultInner {
    let (conn, first, _) = f.accepted().await?;
    drop(conn);
    let (_, again) = f.handshake().await.map_err(|e| {
        format!("after the connection dropped: {e} (the reconnect backoff may be at most 30 s)")
    })?;
    if again != first {
        return Err("the Initialize after reconnecting differs from the first".into());
    }
    Ok(Outcome::Pass)
}

async fn closes_on_violation(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, _, _) = f.accepted().await?;
    // A Ping frame with framing version 9.
    let mut frame = encode_frame(&header(MsgCode::Ping), &Ping { nonce: 1 }.encode_to_vec());
    frame[4] = 9;
    conn.writer.raw(&frame).await?;
    conn.reader.closed(Duration::from_secs(5)).await?;
    Ok(Outcome::Pass)
}

/// A plugin offering `REDIRECT` that's sent to other hubs (a port nobody
/// listens on, then a second listener) skips the dead one and connects to
/// the next with the same `Initialize`; once that connection drops and no
/// hub of the redirect answers, the plugin comes back to the hub it was
/// given.
async fn follows_redirect(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, first) = f.handshake().await?;
    // Optional: a cluster proxies the connection of a plugin without it.
    if !first.capabilities.contains(&(Capability::Redirect as i32)) {
        return Ok(Outcome::Pass);
    }
    let local = f.listener.local_addr().map_err(|e| e.to_string())?;
    let other = tokio::net::TcpListener::bind((local.ip(), 0))
        .await
        .map_err(|e| format!("second fake hub: {e}"))?;
    let port = other.local_addr().map_err(|e| e.to_string())?.port();
    // A port nobody listens on (bound, then let go).
    let dead = tokio::net::TcpListener::bind((local.ip(), 0))
        .await
        .and_then(|l| l.local_addr())
        .map_err(|e| format!("a free port: {e}"))?
        .port();
    let host = match &f.target.remote {
        Some(r) => r.hub_host(),
        None => local.ip().to_string(),
    };
    conn.writer
        .send(&Shutdown {
            reason: "trellis audit: the node runs elsewhere".into(),
            redirect: Some(Redirect {
                hubs: [dead, port]
                    .into_iter()
                    .map(|port| HubAddress {
                        host: host.trim_matches(['[', ']']).to_string(),
                        port: u32::from(port),
                    })
                    .collect(),
            }),
        })
        .await?;
    let (stream, _) = tokio::time::timeout(Duration::from_secs(10), other.accept())
        .await
        .map_err(|_| "the plugin didn't connect to the live hub it was redirected to within 10 s (the first named doesn't answer)")?
        .map_err(|e| format!("accept: {e}"))?;
    let mut second = crate::hub::Conn::from_stream(stream);
    let frame = second
        .reader
        .frame(Duration::from_secs(10))
        .await?
        .ok_or("the plugin closed the redirected connection before Initialize")?;
    if frame.code() != MsgCode::Initialize {
        return Err(format!(
            "the first frame to the redirected hub is {:?}, not Initialize",
            frame.code()
        ));
    }
    if decode::<flwrs_plugin::schema::protocol::Initialize>(&frame)? != first {
        return Err("the Initialize sent to the redirected hub differs from the first".into());
    }
    drop(conn);
    // Lost there: the redirect's hubs tried again (the live one goes last,
    // so the dead one first), then back to the hub it was given (within
    // the 30 s backoff). The second hub stops listening meanwhile.
    drop(second);
    drop(other);
    let (_, again) = tokio::time::timeout(Duration::from_secs(35), f.handshake())
        .await
        .map_err(|_| "after losing the redirected connection, the plugin didn't come back to its own hub")?
        .map_err(|e| format!("after losing the redirected connection: {e}"))?;
    if again != first {
        return Err("the Initialize after coming back differs from the first".into());
    }
    Ok(Outcome::Pass)
}

/// The fake hub never enables `LIVE_FEED`, so a plugin offering it must keep
/// quiet about it: not even an announcement.
async fn live_feed(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, init, _) = f.accepted().await?;
    if !init.capabilities.contains(&(Capability::LiveFeed as i32)) {
        return Ok(Outcome::Pass); // nothing to break
    }
    let watch = async {
        loop {
            match conn.reader.read_next().await {
                Ok(Some(frame)) if frame.code() == MsgCode::LiveFeed => {
                    return Err("LIVE_FEED sent though the hub didn't enable it".to_string());
                }
                Ok(Some(_)) => {}
                Ok(None) => return Err("the plugin closed the connection".into()),
                Err(_) => return Ok(Outcome::Pass),
            }
        }
    };
    // Quiet about it until the deadline: a pass.
    tokio::time::timeout(Duration::from_millis(500), watch)
        .await
        .unwrap_or(Ok(Outcome::Pass))
}

/// The hub may leave `RESERVATIONS` off (an older hub): a plugin offering it
/// must then keep its requests to itself. (When it's on, the fake hub grants
/// every request in every case.)
async fn reservations(f: &mut Fixture) -> CaseResultInner {
    let (mut conn, init, _) = f.accepted_as(&[], false).await?;
    if !init
        .capabilities
        .contains(&(Capability::Reservations as i32))
    {
        return Ok(Outcome::Pass); // nothing to break
    }
    let watch = async {
        loop {
            match conn.reader.read_next().await {
                Ok(Some(frame)) if matches!(frame.code(), MsgCode::Reserve | MsgCode::Release) => {
                    return Err(format!(
                        "{:?} sent though the hub didn't enable RESERVATIONS",
                        frame.code()
                    ));
                }
                Ok(Some(_)) => {}
                Ok(None) => return Err("the plugin closed the connection".into()),
                Err(_) => return Ok(Outcome::Pass),
            }
        }
    };
    tokio::time::timeout(Duration::from_millis(500), watch)
        .await
        .unwrap_or(Ok(Outcome::Pass))
}

/// A node set to keep its state on the server (manifest `state`) needs
/// `STATE` offered. The hub may leave it off (the node set otherwise, an
/// older hub): a plugin offering it must then send no state request. (When
/// it's on, the fake hub answers every request in every case.)
async fn state(f: &mut Fixture) -> CaseResultInner {
    let server = f.target.keeps_state_on_server();
    let (mut conn, init, _) = f.accepted_as(&[], false).await?;
    let offered = init.capabilities.contains(&(Capability::State as i32));
    if server && !offered {
        return Err(
            "the node keeps its state on the server (manifest state), but the plugin doesn't offer STATE"
                .into(),
        );
    }
    if !offered {
        return Ok(Outcome::Pass); // nothing to break
    }
    let watch = async {
        loop {
            match conn.reader.read_next().await {
                Ok(Some(frame)) if crate::state::is_request(frame.code()) => {
                    return Err(format!(
                        "{:?} sent though the hub didn't enable STATE",
                        frame.code()
                    ));
                }
                Ok(Some(_)) => {}
                // A plugin that needs the state may stop without it.
                Ok(None) | Err(_) => return Ok(Outcome::Pass),
            }
        }
    };
    tokio::time::timeout(Duration::from_millis(500), watch)
        .await
        .unwrap_or(Ok(Outcome::Pass))
}

/// A report for people: one line per case.
pub fn report(results: &[CaseResult]) -> String {
    let mut out = String::new();
    for r in results {
        let (status, detail) = match &r.outcome {
            Outcome::Pass => ("PASS", String::new()),
            Outcome::Fail(why) => ("FAIL", format!("\n       {why}")),
            Outcome::Skip(why) => ("SKIP", format!("\n       {why}")),
        };
        out.push_str(&format!("{status}  {:<22} {}{detail}\n", r.name, r.checks));
    }
    let failed = results
        .iter()
        .filter(|r| matches!(r.outcome, Outcome::Fail(_)))
        .count();
    out.push_str(&format!(
        "\n{} cases, {} passed, {} failed, {} skipped\n",
        results.len(),
        results
            .iter()
            .filter(|r| r.outcome == Outcome::Pass)
            .count(),
        failed,
        results
            .iter()
            .filter(|r| matches!(r.outcome, Outcome::Skip(_)))
            .count()
    ));
    out
}
