//-----------------------------------------------------------------------------
// Copyright (c) 2026, contributors to the cloudcoms/rust-oracledb fork.
//
// This file is dual-licensed under the same terms as the rest of this crate:
// the Universal Permissive License (UPL) 1.0 as shown at
// https://oss.oracle.com/licenses/upl and Apache License 2.0 as shown at
// http://www.apache.org/licenses/LICENSE-2.0. You may choose either license.
//-----------------------------------------------------------------------------

//-----------------------------------------------------------------------------
// tests.rs (client module)
//
// Exercises the break and timeout handling of the client against a scripted
// loopback peer that speaks just enough of the TNS framing. No database is
// involved; the database side of these exchanges (ORA-01013 and session
// reuse) is covered by tests/test_3600_break.rs.
//-----------------------------------------------------------------------------

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use super::Client;
use crate::config::Config;
use crate::constants;
use crate::error::ErrorKind;
use crate::messages::PingMessage;

/// The peer side of the loopback connection.
struct Peer {
    sock: TcpStream,
}

impl Peer {
    /// Reads one packet and returns its type and body (after the 8-byte
    /// header, including the data flags of data packets).
    fn read_packet(&mut self) -> (u8, Vec<u8>) {
        let mut len = [0u8; 2];
        self.sock.read_exact(&mut len).unwrap();
        let len = u16::from_be_bytes(len) as usize;
        let mut rest = vec![0u8; len - 2];
        self.sock.read_exact(&mut rest).unwrap();
        (rest[2], rest[6..].to_vec())
    }

    /// Reads one packet and asserts that it is a marker of the given type.
    fn expect_marker(&mut self, marker_type: u8) {
        let (packet_type, body) = self.read_packet();
        assert_eq!(packet_type, constants::PACKET_TYPE_MARKER);
        assert_eq!(body, [1, 0, marker_type]);
    }

    /// Reads one packet and asserts that it is a data packet (a request).
    fn expect_request(&mut self) {
        let (packet_type, _) = self.read_packet();
        assert_eq!(packet_type, constants::PACKET_TYPE_DATA);
    }

    fn send(&mut self, packet_type: u8, body: &[u8]) {
        let len = u16::try_from(body.len() + 8).unwrap();
        let mut bytes = len.to_be_bytes().to_vec();
        bytes.extend([0, 0, packet_type, 0, 0, 0]);
        bytes.extend(body);
        self.sock.write_all(&bytes).unwrap();
        self.sock.flush().unwrap();
    }

    fn send_marker(&mut self, marker_type: u8) {
        self.send(constants::PACKET_TYPE_MARKER, &[1, 0, marker_type]);
    }

    /// Sends a complete response consisting of a single status message.
    fn send_status(&mut self) {
        let body = [0, 0, constants::TTC_MSG_TYPE_STATUS, 0, 0];
        self.send(constants::PACKET_TYPE_DATA, &body);
    }

    /// Answers an interrupt the way Oracle Database 23 answers an in-band
    /// interrupt (seen in packet traces of the break-live workflow): a reset
    /// marker straight away, then, once the client's reset marker arrives,
    /// the response (ORA-01013 there).
    fn answer_with_reset_marker(&mut self) {
        self.send_marker(constants::MARKER_TYPE_RESET);
        self.expect_marker(constants::MARKER_TYPE_RESET);
        self.send_status();
    }

    /// Answers an interrupt with a break marker first, then a reset marker
    /// after the client's reset marker, then the response. python-oracledb
    /// accepts this form too.
    fn answer_with_break_marker(&mut self) {
        self.send_marker(constants::_MARKER_TYPE_BREAK);
        self.expect_marker(constants::MARKER_TYPE_RESET);
        self.send_marker(constants::MARKER_TYPE_RESET);
        self.send_status();
    }
}

/// Returns a client connected to a peer running the given script.
fn connect<F>(script: F) -> (Client, thread::JoinHandle<()>)
where
    F: FnOnce(&mut Peer) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        script(&mut Peer { sock });
    });
    // a connect string gives the default SDU; nothing connects to it
    let config = Config::default()
        .set_connect_string(&format!("{addr}/service"))
        .unwrap();
    let mut client = Client::new(config, String::new());
    // beta.5 no longer allocates the transport packet buffer in new().
    client.transport.set_max_packet_size(8192);
    client
        .transport
        .connect_stream_for_test(TcpStream::connect(addr).unwrap());
    // a client and peer script that disagree fail the test instead of
    // hanging it (tests that need another call timeout set their own)
    client.set_call_timeout(Some(Duration::from_secs(5))).unwrap();
    (client, peer)
}

fn ping(client: &mut Client) -> Result<(), crate::Error> {
    client.process_message(&mut PingMessage::new()).map(|_| ())
}

#[test]
fn interrupt_during_a_call_sends_marker_and_resets() {
    let (sent_send, sent_recv) = mpsc::channel::<Instant>();
    let (mut client, peer) = connect(move |peer| {
        peer.expect_request();
        peer.expect_marker(constants::MARKER_TYPE_INTERRUPT);
        sent_send.send(Instant::now()).unwrap();
        peer.answer_with_reset_marker();
        // the session is usable afterwards
        peer.expect_request();
        peer.send_status();
    });
    let handle = client.break_state().handle();
    let requested = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        handle.interrupt();
        Instant::now()
    });
    ping(&mut client).unwrap();
    let requested_at = requested.join().unwrap();
    let delay = sent_recv.recv().unwrap() - requested_at;
    assert!(delay < Duration::from_millis(400), "interrupt took {delay:?}");
    assert!(!client.break_in_progress);
    assert!(!client.break_state.is_requested());
    ping(&mut client).unwrap();
    peer.join().unwrap();
}

#[test]
fn late_interrupt_answer_is_consumed_before_the_next_call() {
    let (mut client, peer) = connect(|peer| {
        peer.expect_request();
        // the request was pending, so the interrupt follows the call
        peer.expect_marker(constants::MARKER_TYPE_INTERRUPT);
        // the call completes before the database acts on the interrupt
        peer.send_status();
        peer.answer_with_reset_marker();
        peer.expect_request();
        peer.send_status();
    });
    client.break_state().handle().interrupt();
    ping(&mut client).unwrap();
    assert!(!client.break_in_progress);
    // without draining, this call would read the stale break marker
    ping(&mut client).unwrap();
    peer.join().unwrap();
}

#[test]
fn interrupt_answered_with_a_break_marker_also_resets() {
    let (mut client, peer) = connect(|peer| {
        peer.expect_request();
        peer.expect_marker(constants::MARKER_TYPE_INTERRUPT);
        peer.answer_with_break_marker();
        peer.expect_request();
        peer.send_status();
    });
    let handle = client.break_state().handle();
    let requested = thread::spawn(move || {
        thread::sleep(Duration::from_millis(150));
        handle.interrupt();
    });
    ping(&mut client).unwrap();
    requested.join().unwrap();
    assert!(!client.break_in_progress);
    ping(&mut client).unwrap();
    peer.join().unwrap();
}

#[test]
fn call_timeout_still_interrupts_while_polling() {
    let (sent_send, sent_recv) = mpsc::channel::<Instant>();
    let (mut client, peer) = connect(move |peer| {
        peer.expect_request();
        peer.expect_marker(constants::MARKER_TYPE_INTERRUPT);
        sent_send.send(Instant::now()).unwrap();
        // the timeout recovery sends its reset without waiting
        peer.expect_marker(constants::MARKER_TYPE_RESET);
        peer.send_marker(constants::MARKER_TYPE_RESET);
        peer.send_status();
        peer.expect_request();
        peer.send_status();
    });
    let _handle = client.break_state().handle();
    client.set_call_timeout(Some(Duration::from_millis(350))).unwrap();
    let started = Instant::now();
    let err = ping(&mut client).unwrap_err();
    assert_eq!(err.kind(), &ErrorKind::CallTimeoutExceeded);
    let waited = sent_recv.recv().unwrap() - started;
    assert!(waited >= Duration::from_millis(350), "fired after {waited:?}");
    assert!(waited < Duration::from_millis(800), "fired after {waited:?}");
    ping(&mut client).unwrap();
    peer.join().unwrap();
}

#[test]
fn unacknowledged_interrupt_closes_after_one_call_timeout() {
    let (done_send, done_recv) = mpsc::channel::<()>();
    let (mut client, peer) = connect(move |peer| {
        peer.expect_request();
        peer.expect_marker(constants::MARKER_TYPE_INTERRUPT);
        // never answer, like a server busy in DBMS_SESSION.SLEEP()
        done_recv.recv().unwrap();
    });
    let handle = client.break_state().handle();
    client.set_call_timeout(Some(Duration::from_millis(300))).unwrap();
    handle.interrupt();
    let started = Instant::now();
    let err = ping(&mut client).unwrap_err();
    let elapsed = started.elapsed();
    done_send.send(()).unwrap();
    assert_eq!(err.kind(), &ErrorKind::UnableToRecover);
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    peer.join().unwrap();
}

#[test]
fn polling_does_not_change_the_reported_call_timeout() {
    let (mut client, peer) = connect(|peer| {
        peer.expect_request();
        peer.send_status();
    });
    let timeout = Some(Duration::from_secs(5));
    client.set_call_timeout(timeout).unwrap();
    assert_eq!(client.transport.get_read_timeout().unwrap(), timeout);
    assert_eq!(client.transport.get_write_timeout().unwrap(), timeout);
    let _handle = client.break_state().handle();
    ping(&mut client).unwrap();
    assert_eq!(client.get_call_timeout().unwrap(), timeout);
    assert_eq!(
        client.transport.get_read_timeout().unwrap(),
        Some(super::BREAK_POLL_INTERVAL)
    );
    assert_eq!(client.transport.get_write_timeout().unwrap(), timeout);
    peer.join().unwrap();
}

#[test]
fn connect_timeout_bounds_a_silent_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_send, done_recv) = mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        // accept the TCP connection but never answer the connect packet
        let (_sock, _) = listener.accept().unwrap();
        done_recv.recv().unwrap();
    });
    let config = Config::default()
        .set_connect_string(&format!("127.0.0.1:{port}/service"))
        .unwrap()
        .set_connect_timeout(Some(Duration::from_millis(300)));
    let mut client = Client::new(config, String::new());
    let started = Instant::now();
    let err = client.connect().err().unwrap();
    let elapsed = started.elapsed();
    done_send.send(()).unwrap();
    assert_eq!(err.kind(), &ErrorKind::ConnectTimeoutExceeded);
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    peer.join().unwrap();
}

#[cfg(feature = "tls")]
#[test]
fn connect_timeout_bounds_a_silent_tcps_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_send, done_recv) = mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        // A TCP listener accepts the connection but never completes TLS.
        let (_sock, _) = listener.accept().unwrap();
        done_recv.recv().unwrap();
    });
    let descriptor = format!(
        "(DESCRIPTION=(ADDRESS=(PROTOCOL=tcps)(HOST=127.0.0.1)(PORT={port}))\
         (CONNECT_DATA=(SERVICE_NAME=service)))"
    );
    let config = Config::default()
        .set_connect_string(&descriptor)
        .unwrap()
        .set_connect_timeout(Some(Duration::from_millis(300)));
    let mut client = Client::new(config, String::new());
    let started = Instant::now();
    let err = client.connect().err().unwrap();
    let elapsed = started.elapsed();
    done_send.send(()).unwrap();
    assert_eq!(err.kind(), &ErrorKind::ConnectTimeoutExceeded);
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
    peer.join().unwrap();
}

#[cfg(not(feature = "tls"))]
#[test]
fn tcps_fails_closed_when_tls_feature_disabled() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let descriptor = format!(
        "(DESCRIPTION=(ADDRESS=(PROTOCOL=tcps)(HOST=127.0.0.1)(PORT={port}))\
         (CONNECT_DATA=(SERVICE_NAME=service)))"
    );
    let config = Config::default().set_connect_string(&descriptor).unwrap();
    let mut client = Client::new(config, String::new());
    let err = client.connect().err().unwrap();
    assert_eq!(err.kind(), &ErrorKind::TlsOperation);
}

#[test]
fn connect_retry_delay_stops_at_overall_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    // No listener remains; the initial TCP dial is refused immediately.
    drop(listener);
    let descriptor = format!(
        "(DESCRIPTION=(RETRY_COUNT=3)(RETRY_DELAY=5)\
         (ADDRESS=(PROTOCOL=tcp)(HOST=127.0.0.1)(PORT={port}))\
         (CONNECT_DATA=(SERVICE_NAME=service)))"
    );
    let config = Config::default()
        .set_connect_string(&descriptor)
        .unwrap()
        .set_connect_timeout(Some(Duration::from_millis(300)));
    let mut client = Client::new(config, String::new());
    let started = Instant::now();
    let err = client.connect().err().unwrap();
    let elapsed = started.elapsed();
    assert_eq!(err.kind(), &ErrorKind::ConnectTimeoutExceeded);
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
}

#[test]
fn connect_without_retry_does_not_sleep_after_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    // Easy Connect adds its own retry policy; use an explicit no-retry
    // descriptor to isolate the bug (sleep after the last attempt).
    let descriptor = format!(
        "(DESCRIPTION=(RETRY_COUNT=0)(RETRY_DELAY=5)\
         (ADDRESS=(PROTOCOL=tcp)(HOST=127.0.0.1)(PORT={port}))\
         (CONNECT_DATA=(SERVICE_NAME=service)))"
    );
    let config = Config::default().set_connect_string(&descriptor).unwrap();
    let mut client = Client::new(config, String::new());
    let started = Instant::now();
    assert!(client.connect().is_err());
    let elapsed = started.elapsed();
    // A refused TCP dial can take ~2s on Windows. The explicit five-second
    // retry delay must NOT be added after the final failed attempt.
    assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
}

#[test]
fn national_text_obeys_the_negotiated_charset_on_the_wire_path() {
    use crate::db_value::DbValue;
    use crate::metadata::Metadata;
    use crate::read_buffer::WireBytes;
    use crate::wire_value::WireValue;

    let mut client = Client::new(Config::default(), String::new());
    let text = "한글\u{1f604}";
    let utf16 = crate::utils::string_to_utf16be_bytes(text);
    let cesu8 = b"\xed\x95\x9c\xea\xb8\x80\xed\xa0\xbd\xed\xb8\x84";
    for ty in [
        crate::DB_TYPE_NCHAR,
        crate::DB_TYPE_NVARCHAR,
        crate::DB_TYPE_LONG_NVARCHAR,
    ] {
        let metadata = Metadata::new_scalar("N", ty, 12);
        for (id, bytes) in [
            (constants::CHARSET_ID_CESU8, WireBytes::Borrowed(cesu8)),
            (
                constants::CHARSET_ID_UTF16,
                WireBytes::Owned(utf16.clone().into_boxed_slice()),
            ),
        ] {
            client.set_charset_ids(constants::CHARSET_ID_UTF8, id);
            let decoded = DbValue::from_wire_value(
                WireValue::NationalText(bytes),
                &client,
                &metadata,
            )
            .unwrap();
            assert!(matches!(decoded, DbValue::String(s) if s == text));
        }
    }
}

#[cfg(not(feature = "tls"))]
#[test]
fn token_authentication_never_falls_back_to_tcp() {
    for cfg in [
        Config::default().set_token("test"),
        Config::default().set_token_and_private_key("test", "test"),
    ] {
        let cfg = cfg.set_connect_string("127.0.0.1:1/service").unwrap();
        let mut client = Client::new(cfg, String::new());
        assert_eq!(
            client.connect().err().unwrap().kind(),
            &ErrorKind::AuthRequiresTcps
        );
    }
}

#[test]
fn ltz_uses_the_database_offset_and_preserves_fractions() {
    use crate::OracleIntervalDS;
    use crate::OracleTimestamp;
    let mut client = Client::new(Config::default(), String::new());
    for (hours, minutes, local, expected) in [
        (9, 0, (2024, 3, 1, 0, 30), (2024, 2, 29, 15, 30)),
        (-5, -30, (2025, 12, 31, 20, 0), (2026, 1, 1, 1, 30)),
        (0, 0, (9999, 12, 31, 23, 59), (9999, 12, 31, 23, 59)),
    ] {
        client.set_db_timezone_offset(OracleIntervalDS::new(
            0, hours, minutes, 0, 0,
        ));
        let (y, m, d, h, min) = local;
        let date =
            OracleTimestamp::new_timestamp(y, m, d, h, min, 59, 123_456_789)
                .unwrap();
        let value = date
            .adjust_timestamp_ltz_to_utc(
                client.db_timezone_offset_seconds().unwrap(),
            )
            .unwrap();
        assert_eq!(
            (
                value.year(),
                value.month(),
                value.day(),
                value.hour(),
                value.minute()
            ),
            expected
        );
        assert_eq!(value.second(), 59);
        assert_eq!(value.nanoseconds(), 123_456_789);
        assert!(value.is_utc());
    }
    client.set_db_timezone_offset(OracleIntervalDS::new(1, 0, 0, 0, 0));
    assert!(matches!(
        client.db_timezone_offset_seconds().unwrap_err().kind(),
        ErrorKind::NotImplemented(_)
    ));
    for (year, offset) in [(1, 3600), (-4712, 3600)] {
        let date = OracleTimestamp::new_date(year, 1, 1).unwrap();
        assert!(matches!(
            date.adjust_timestamp_ltz_to_utc(offset).unwrap_err().kind(),
            ErrorKind::OutOfRange(_)
        ));
    }
    let last =
        OracleTimestamp::new_timestamp(9999, 12, 31, 23, 59, 59, 0).unwrap();
    assert!(matches!(
        last.adjust_timestamp_ltz_to_utc(-3600).unwrap_err().kind(),
        ErrorKind::OutOfRange(_)
    ));
}
