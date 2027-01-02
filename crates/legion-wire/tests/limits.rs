//! A length a peer claims is refused before memory is taken for it, and so is whatever else a
//! stranger sends: the line of an invitation, a claim, a list.
//!
//! Each test runs in a process of its own, because the counting allocator counts for all of it.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::process::ExitCode;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use legion_os::capped_alloc::{CappedAlloc, peak_bytes, set_memory_cap};
use legion_wire::codes::{Claim, JoinCode};
use legion_wire::fleet_code::FleetCode;
use legion_wire::frame::put_varint;
use legion_wire::guest_code::GuestCode;
use legion_wire::line::read_from;
use legion_wire::peers::{Change, FleetList, RelayList, SignedList};
use legion_wire::secret::contains_secret;
use legion_wire::{
    FrameReader, MAX_CONTROL, MAX_DATA, MAX_JOIN, MAX_OPEN, PeerKey, WireError, tag,
};
use serde_json::json;
use tokio::io::AsyncReadExt;

#[global_allocator]
static COUNTING: CappedAlloc = CappedAlloc::new();

/// The one buffer a reader starts with, and little more.
const LITTLE: usize = 40 * 1024;

fn head(tag: u8, len: u64) -> Vec<u8> {
    let mut bytes = vec![tag];
    put_varint(&mut bytes, len);
    bytes
}

/// Reads `bytes`, after which the stream stays open, and gives the error and the most memory that was
/// used for it. Zeros follow them, as many as the reader wants, if `more` is set.
fn refused(bytes: &[u8], limit: Option<usize>, more: bool) -> (WireError, usize) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let rest = if more { u64::MAX } else { 0 };
    let stream = bytes.chain(tokio::io::repeat(0).take(rest));
    let mut reader = match limit {
        Some(limit) => FrameReader::with_limit(stream, limit),
        None => FrameReader::new(stream),
    };
    set_memory_cap(1 << 30);
    let error = runtime.block_on(async {
        loop {
            match reader.next().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("it was read"),
                Err(error) => return error,
            }
        }
    });
    let peak = peak_bytes();
    set_memory_cap(0);
    (error, peak)
}

/// Every row of the table of limits, each with one byte too many.
fn a_body_over_its_limit() {
    let data = MAX_DATA + 4096;
    let rows: &[(&[u8], usize, usize)] = &[
        (&[tag::OPEN, tag::START], MAX_OPEN, MAX_OPEN),
        (
            &[
                tag::END,
                tag::FAIL,
                tag::OK,
                tag::READY,
                tag::ATTACH,
                tag::SHARE,
                tag::READ,
                tag::WAIT,
                tag::HOLD_HELLO,
                tag::STATE,
                tag::EXIT,
                tag::REFUSED,
                tag::PIPE_CLOSE,
                tag::ACCEPTED,
                tag::NOTICE,
                tag::HELLO,
                tag::BYE,
                tag::BYE_OK,
                tag::NOTE,
            ],
            MAX_CONTROL,
            MAX_CONTROL,
        ),
        (
            &[
                tag::DATA,
                tag::MARK,
                tag::ERR,
                tag::INPUT,
                tag::OUTPUT,
                tag::SNAPSHOT,
                tag::REPLY,
            ],
            data,
            MAX_DATA,
        ),
        (
            &[
                tag::EOF,
                tag::HOLD_ACK,
                tag::RESIZE,
                tag::SIGNAL,
                tag::INEOF,
                tag::DETACH,
                tag::HOLD_CLOSE,
                tag::STOP,
                tag::INPUT_ACK,
                tag::PIPE_ACK,
                tag::STAY,
            ],
            1024,
            1024,
        ),
    ];
    for (tags, wire, raw) in rows {
        for tag in *tags {
            for len in [*wire as u64 + 1, 1 << 31, (1 << 62) - 1] {
                let (error, peak) = refused(&head(*tag, len), None, true);
                assert!(
                    matches!(error, WireError::TooBig { tag: of, len: said } if of == *tag && said == len),
                    "{tag:#x}: {error}"
                );
                assert!(peak < LITTLE, "{tag:#x} took {peak} bytes");
            }
            // The same once it is unpacked: what it says of itself is enough.
            for len in [*raw as u64 + 1, (1 << 62) - 1] {
                let mut bytes = head(*tag | 0x80, 20);
                put_varint(&mut bytes, len);
                let (error, peak) = refused(&bytes, None, false);
                assert!(
                    matches!(error, WireError::TooBig { len: said, .. } if said == len),
                    "{tag:#x}: {error}"
                );
                assert!(peak < LITTLE, "{tag:#x} took {peak} bytes");
            }
        }
    }
    // Invited machines, guests and the long answers to them: one limit for all types.
    for limit in [MAX_JOIN, MAX_DATA] {
        let (error, peak) = refused(&head(tag::OPEN, limit as u64 + 1), Some(limit), true);
        assert!(matches!(error, WireError::TooBig { .. }), "{error}");
        assert!(peak < LITTLE, "took {peak} bytes");
    }
}

/// A length that is longer than it needs to be, with room for a large number in it.
fn an_overlong_length() {
    for bytes in [
        &[tag::DATA, 0x40, 5][..],
        &[tag::DATA, 0x80, 0, 0x3F, 0xFF],
        &[tag::DATA, 0xC0, 0, 0, 0, 0x3F, 0xFF, 0xFF, 0xFF],
    ] {
        let (error, peak) = refused(bytes, None, true);
        assert!(matches!(error, WireError::Bad(_)), "{error}");
        assert!(peak < LITTLE, "took {peak} bytes");
    }
}

/// A length within its limit costs memory only as its bytes arrive.
fn a_length_that_nothing_follows() {
    let (error, peak) = refused(&head(tag::DATA, MAX_DATA as u64), None, false);
    assert!(matches!(error, WireError::Io(_)), "{error}");
    assert!(peak < LITTLE, "took {peak} bytes");
}

/// A frame that is skipped is not kept.
fn a_frame_that_is_skipped() {
    let mut bytes = head(0x40 | 0x2F, 1_000_000);
    bytes.extend_from_slice(&vec![0; 1_000_000]);
    bytes.extend_from_slice(&[0x2F, 0]);
    let (error, peak) = refused(&bytes, None, false);
    assert!(matches!(error, WireError::Unknown { tag: 0x2F }), "{error}");
    assert!(peak < LITTLE, "took {peak} bytes");
}

/// Numbers that look random and are the same in each run.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, most: usize) -> usize {
        (self.next() % most as u64) as usize
    }
}

/// Changes a good text in one to four places: a byte, a part that is gone, doubled or repeated many
/// times, or a word that means something in JSON.
fn mutate(good: &str, random: &mut Random, longest: usize) -> String {
    const WORDS: &[&str] = &[
        "null",
        "[]",
        "{}",
        "[[",
        "{\"a\":",
        "-1",
        "1e999",
        "99999999999999999999",
        "\"",
        "\\u0000",
        "\\ud800",
        "\u{1f600}",
        "true",
        ",",
        "\n",
    ];
    let mut bytes = good.as_bytes().to_vec();
    for _ in 0..=random.below(4) {
        let at = random.below(bytes.len().max(1)).min(bytes.len());
        let end = (at + random.below(40)).min(bytes.len());
        match random.below(6) {
            0 if at < bytes.len() => bytes[at] = random.next() as u8 & 0x7F,
            1 => drop(bytes.drain(at..end)),
            2 => {
                let part = bytes[at..end].to_vec();
                bytes.splice(at..at, part);
            }
            3 => {
                let part = bytes[at..end].repeat(1 + random.below(50));
                bytes.splice(at..at, part);
            }
            4 => bytes.truncate(at),
            _ => {
                let word = WORDS[random.below(WORDS.len())];
                bytes.splice(at..end, word.bytes());
            }
        }
    }
    bytes.truncate(longest);
    String::from_utf8_lossy(&bytes).into_owned()
}

const MUTATIONS: usize = 200_000;
/// What a text may cost for each of its bytes: a value of JSON takes two of them and 32 in memory,
/// and a list that grows holds both its old and its new room.
const FOR_EACH_BYTE: usize = 64;

/// Runs `read` on many damaged forms of `good`, none longer than `longest`, and sees that none of
/// them costs more memory than its length allows. Gives how many were taken all the same, so that a
/// test can tell that they came far enough.
fn damaged(good: &[String], longest: usize, mut read: impl FnMut(&str) -> bool) -> usize {
    let mut random = Random(0x1234_5678_9ABC_DEF1);
    let mut taken = 0;
    for turn in 0..MUTATIONS {
        let text = mutate(&good[turn % good.len()], &mut random, longest);
        set_memory_cap(1 << 30);
        taken += usize::from(read(&text));
        let peak = peak_bytes();
        set_memory_cap(0);
        assert!(peak < longest * FOR_EACH_BYTE, "{peak} bytes for {text}");
    }
    taken
}

/// Longer than any invitation.
const LINE: usize = 20 * 1024;

fn lines() -> [String; 2] {
    let (fleet, by) = (PeerKey::from_seed(&[1; 32]), PeerKey::from_seed(&[2; 32]));
    let relay = "https://relay.example".to_owned();
    let addrs = vec!["192.0.2.10:41414".to_owned()];
    let until = 1_800_000_000;
    [
        JoinCode::new(fleet, by, &[3; 32], until, vec![relay.clone()], addrs).to_line(),
        GuestCode::new(by, relay, &[4; 32], "notes".to_owned(), until).to_line(),
    ]
}

/// Looks at a line as somebody pastes it, and as the log does.
fn look_at(line: &str) -> bool {
    contains_secret(line.as_bytes());
    let _ = read_from(line.as_bytes());
    JoinCode::parse(line).is_some() || GuestCode::parse(line).is_some()
}

fn a_damaged_line() {
    assert!(lines().iter().all(|line| look_at(line)));
    damaged(&lines(), LINE, look_at);
}

/// The line is whole, and what it holds is damaged.
fn a_line_of_nonsense() {
    let inside = lines().map(|line| {
        let (_, text) = line.split_once("-1.").unwrap();
        String::from_utf8(URL_SAFE_NO_PAD.decode(text).unwrap()).unwrap()
    });
    let mut turn = 0;
    let taken = damaged(&inside, LINE / 2, |json| {
        turn += 1;
        let text = URL_SAFE_NO_PAD.encode(json);
        let line = format!("legion-join-1.{text}");
        // Somebody who pastes it wipes 32 KiB each time, which takes longer than all the rest.
        if turn % 10 == 0 {
            return look_at(&line);
        }
        JoinCode::parse(&line).is_some()
            || GuestCode::parse(&format!("legion-guest-1.{text}")).is_some()
    });
    assert!(taken > 100, "{taken}");
}

fn a_damaged_claim() {
    let binding = [5; 32];
    let machine = Claim {
        machine: Some(
            serde_json::from_str(r#"{"name":"laptop","addrs":["192.0.2.10:41414"]}"#).unwrap(),
        ),
        ..Claim::new(&[6; 32], &binding)
    };
    let phone = Claim {
        enrol: Some(serde_json::from_str(r#"{"name":"phone","keys":[1,[2,{"a":null}]]}"#).unwrap()),
        ..Claim::new(&[7; 32], &binding)
    };
    let own = [machine.key, phone.key];
    let good = [machine, phone].map(|claim| serde_json::to_string(&claim).unwrap());
    let taken = damaged(&good, MAX_JOIN, |text| {
        let claim = serde_json::from_str::<Claim>(text).ok();
        let holds = claim.filter(|claim| claim.holds(&binding));
        // Whatever else was damaged, nobody gets in with a key that is not his.
        holds.is_some_and(|claim| own.contains(&claim.key))
    });
    assert!(taken > 100, "{taken}");
}

fn list(fleet: PeerKey) -> String {
    let key = |number: u8| PeerKey::from_seed(&[number; 32]);
    json!({
        "v": 1, "n": 4, "fleet": fleet, "at": "2027-01-01T12:06:00Z", "on": "tower",
        "machines": [
            {"key": key(1), "name": "tower", "system": "linux", "principal": "owner",
             "door": key(2), "addrs": ["192.0.2.10:41414"]},
            {"key": key(3), "name": "pi", "principal": "helper", "requires": ["colour"]},
        ],
        "phones": [{"key": key(4), "name": "phone", "pairing": "4f2a"}],
        "relays": [{"url": "https://relay.example", "key": key(5)}],
        "removed": [{"key": key(6), "name": "laptop", "stolen": true, "ssh": ["ssh-rsa A"]}],
        "answered": ["00112233445566ff"],
    })
    .to_string()
}

/// From a stranger, who cannot sign: nothing but what was signed is taken.
fn a_damaged_list() {
    let code = FleetCode::new().unwrap();
    let fleet = code.key().public();
    let read: FleetList = serde_json::from_str(&list(fleet)).unwrap();
    let signed = code.key().sign(&read, &|_| true).unwrap();
    let for_relay = RelayList {
        v: 1,
        relay: signed.relay.clone(),
        relay_sig: signed.relay_sig.clone(),
        until: Vec::new(),
    };
    let good = [
        serde_json::to_string(&signed).unwrap(),
        serde_json::to_string(&for_relay).unwrap(),
    ];
    let longest = good[0].len() * 4;
    let taken = damaged(&good, longest, |text| {
        let at_machine = serde_json::from_str::<SignedList>(text)
            .is_ok_and(|list| list.open(&fleet).is_ok_and(|(open, _)| open == read));
        let at_relay = serde_json::from_str::<RelayList>(text)
            .is_ok_and(|list| list.open(&fleet).is_ok_and(|(open, _)| open.n == read.n));
        at_machine || at_relay
    });
    assert!(taken > 100, "{taken}");
}

/// From somebody who has the key, as after a fault in another version: the text itself is damaged,
/// and its signature is good. So all that is left to hold it up is the check.
fn a_list_of_nonsense() {
    let text = list(FleetCode::new().unwrap().key().public());
    let key = |number: u8| PeerKey::from_seed(&[number; 32]);
    let changes = [
        json!({"do": "remove", "key": key(1), "stolen": true, "ssh": ["ssh-rsa B"]}),
        json!({"do": "add", "machine": {"key": key(7), "name": "shed", "principal": "owner"},
               "replaces": key(3)}),
        json!({"do": "add_phone", "phone": {"key": key(6), "name": "tv", "pairing": "5"}}),
        json!({"do": "remove_relay", "url": "https://relay.example"}),
    ]
    .map(|change| serde_json::from_value::<Change>(change).unwrap());
    let longest = text.len() * 4;
    let taken = damaged(&[text], longest, |text| {
        let Ok(list) = serde_json::from_str::<FleetList>(text) else {
            return false;
        };
        for change in &changes {
            if let Ok(next) = list.next(std::slice::from_ref(change), &[], "", "") {
                assert_eq!(next.check(), Ok(()), "{text}");
            }
        }
        list.check().is_ok()
    });
    assert!(taken > 100, "{taken}");
}

fn main() -> ExitCode {
    legion_testkit::main(
        &[
            ("a_body_over_its_limit", a_body_over_its_limit as fn()),
            ("an_overlong_length", an_overlong_length),
            (
                "a_length_that_nothing_follows",
                a_length_that_nothing_follows,
            ),
            ("a_frame_that_is_skipped", a_frame_that_is_skipped),
            ("a_damaged_line", a_damaged_line),
            ("a_line_of_nonsense", a_line_of_nonsense),
            ("a_damaged_claim", a_damaged_claim),
            ("a_damaged_list", a_damaged_list),
            ("a_list_of_nonsense", a_list_of_nonsense),
        ],
        |test| test(),
    )
}
