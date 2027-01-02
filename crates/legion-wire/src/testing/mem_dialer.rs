//! A dialler whose far side lives in the same process.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Notify;

use crate::BoxFuture;
use crate::code::{Code, Ended};
use crate::dial::{
    DialError, Dialer, Kind, Opened, PathInfo, PeerDatagrams, PeerFacts, PeerRef, ResetCode, Sent,
    StreamIo,
};
use crate::mem::{self, Delay, Shared};

/// How much a stream of a [`MemDialer`] holds in each direction before its writer waits.
const ROOM: usize = 256 * 1024;

type Serve = dyn Fn(Kind, StreamIo) -> BoxFuture<'static, ()> + Send + Sync;

fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Opens streams to a handler in the same process, which a test can cut, delay and refuse.
pub struct MemDialer {
    facts: Mutex<Arc<PeerFacts>>,
    serve: Box<Serve>,
    delay: Delay,
    refuse: Mutex<Option<DialError>>,
    datagrams: Mutex<Option<Arc<dyn PeerDatagrams>>>,
    opened: AtomicUsize,
    /// Both directions of every stream that may still be there.
    streams: Mutex<Vec<Weak<Shared>>>,
    hint: Notify,
}

impl MemDialer {
    /// The value both ends of its connection know.
    pub const BINDING: [u8; 32] = [0xB1; 32];

    /// A far side that says `facts` of itself and gives every stream to `serve`, each in a task of
    /// its own.
    pub fn new(
        facts: PeerFacts,
        serve: impl Fn(Kind, StreamIo) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Arc<MemDialer> {
        Arc::new(MemDialer {
            facts: Mutex::new(Arc::new(facts)),
            serve: Box::new(serve),
            delay: Delay::default(),
            refuse: Mutex::new(None),
            datagrams: Mutex::new(None),
            opened: AtomicUsize::new(0),
            streams: Mutex::new(Vec::new()),
            hint: Notify::new(),
        })
    }

    /// Breaks every open stream as a network does that is gone.
    pub fn cut_all(&self) {
        self.break_all(Ended::connection(Code::Cut));
    }

    /// Breaks every open stream as if the near programs had ended.
    pub fn cancel_all(&self) {
        self.break_all(Ended::stream(Code::Cancelled));
    }

    /// Breaks every open stream in this way.
    pub fn break_all(&self, ended: Ended) {
        for stream in lock(&self.streams).drain(..) {
            if let Some(stream) = stream.upgrade() {
                stream.break_off(ended);
            }
        }
    }

    /// Answers every open with this error from now on, or none of them any more.
    pub fn refuse(&self, error: Option<DialError>) {
        *lock(&self.refuse) = error;
    }

    /// Lets every byte that is sent from now on take so long.
    pub fn delay(&self, one_way: Duration) {
        self.delay.set(one_way);
    }

    /// How many streams were opened.
    pub fn opened(&self) -> usize {
        self.opened.load(Ordering::Relaxed)
    }

    /// Says something else of the far side from now on.
    pub fn set_facts(&self, facts: PeerFacts) {
        *lock(&self.facts) = Arc::new(facts);
    }

    /// The near end that comes with each stream of [`Kind::Dgram`]. Without one they are refused,
    /// since such a stream says nothing by itself.
    pub fn carry(&self, near: Arc<dyn PeerDatagrams>) {
        *lock(&self.datagrams) = Some(near);
    }

    /// Lets everybody who waits for a hint dial again.
    pub fn hint_now(&self) {
        self.hint.notify_waiters();
    }

    /// Two ends of datagrams in memory, the first of the side that dialled. Packets over `limit`
    /// bytes do not go through.
    pub fn datagrams(limit: usize) -> (Arc<MemDatagrams>, Arc<MemDatagrams>) {
        MemDatagrams::pair(limit)
    }

    fn open_now(&self, kind: Kind) -> Result<Opened, DialError> {
        if let Some(error) = lock(&self.refuse).clone() {
            return Err(error);
        }
        let datagrams = match kind {
            Kind::Dgram => {
                Some(
                    lock(&self.datagrams)
                        .clone()
                        .ok_or_else(|| DialError::Unsupported {
                            needs: kind.cap().to_owned(),
                        })?,
                )
            }
            _ => None,
        };
        let (near, far) = (ResetCode::default(), ResetCode::default());
        let (send, far_recv) = mem::pipe(ROOM, self.delay.clone(), near.clone(), far.clone());
        let (far_send, recv) = mem::pipe(ROOM, self.delay.clone(), far.clone(), near.clone());
        let mut streams = lock(&self.streams);
        streams.retain(|stream| stream.strong_count() > 0);
        streams.extend([&send, &far_send].map(|end| Arc::downgrade(&end.shared())));
        drop(streams);
        self.opened.fetch_add(1, Ordering::Relaxed);
        tokio::spawn((self.serve)(
            kind,
            StreamIo::in_memory(far_recv, far_send, far),
        ));
        Ok(Opened {
            io: StreamIo::in_memory(recv, send, near),
            facts: Arc::clone(&lock(&self.facts)),
            binding: MemDialer::BINDING,
            datagrams,
        })
    }
}

impl fmt::Debug for MemDialer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemDialer")
            .field("opened", &self.opened())
            .finish_non_exhaustive()
    }
}

impl Dialer for MemDialer {
    fn open<'a>(
        &'a self,
        _to: &'a PeerRef,
        kind: Kind,
        _wait: Duration,
    ) -> BoxFuture<'a, Result<Opened, DialError>> {
        Box::pin(async move { self.open_now(kind) })
    }

    fn path<'a>(&'a self, _to: &'a PeerRef) -> BoxFuture<'a, Option<PathInfo>> {
        Box::pin(async move { Some(lock(&self.facts).path.clone()) })
    }

    fn hint<'a>(&'a self, _to: &'a PeerRef) -> BoxFuture<'a, ()> {
        Box::pin(self.hint.notified())
    }
}

/// How many bytes of packets wait for a reader that does not come. Older ones are lost then, as in a
/// connection.
const WAITING: usize = 1024 * 1024;

#[derive(Default)]
struct Queue {
    packets: VecDeque<Bytes>,
    bytes: usize,
    closed: bool,
}

#[derive(Default)]
struct Way {
    queue: Mutex<Queue>,
    filled: Notify,
}

impl Way {
    fn close(&self) {
        lock(&self.queue).closed = true;
        self.filled.notify_one();
    }
}

type Lose = dyn Fn(u64) -> bool + Send + Sync;

/// One end of datagrams in memory.
pub struct MemDatagrams {
    conn: u64,
    dialled: bool,
    limit: Arc<Mutex<Option<usize>>>,
    lose: Mutex<Option<Box<Lose>>>,
    sent: AtomicU64,
    out: Arc<Way>,
    back: Arc<Way>,
}

impl MemDatagrams {
    fn pair(limit: usize) -> (Arc<MemDatagrams>, Arc<MemDatagrams>) {
        static CONNECTIONS: AtomicU64 = AtomicU64::new(1);
        let limit = Arc::new(Mutex::new(Some(limit)));
        let (there, back) = (Arc::new(Way::default()), Arc::new(Way::default()));
        let end = |dialled, out: &Arc<Way>, back: &Arc<Way>| {
            Arc::new(MemDatagrams {
                conn: CONNECTIONS.fetch_add(1, Ordering::Relaxed),
                dialled,
                limit: Arc::clone(&limit),
                lose: Mutex::new(None),
                sent: AtomicU64::new(0),
                out: Arc::clone(out),
                back: Arc::clone(back),
            })
        };
        (end(true, &there, &back), end(false, &back, &there))
    }

    /// Changes the largest packet, for both ends. `None` stands for a path that carries none.
    pub fn set_limit(&self, limit: Option<usize>) {
        *lock(&self.limit) = limit;
    }

    /// Loses the packets sent here from now on for which `lost` says so. They are counted from 0.
    pub fn lose(&self, lost: impl Fn(u64) -> bool + Send + Sync + 'static) {
        self.sent.store(0, Ordering::Relaxed);
        *lock(&self.lose) = Some(Box::new(lost));
    }

    /// Ends the connection, for both ends.
    pub fn close(&self) {
        self.out.close();
        self.back.close();
    }
}

impl fmt::Debug for MemDatagrams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemDatagrams")
            .field("conn", &self.conn)
            .field("dialled", &self.dialled)
            .finish_non_exhaustive()
    }
}

impl PeerDatagrams for MemDatagrams {
    fn conn(&self) -> u64 {
        self.conn
    }

    fn dialled(&self) -> bool {
        self.dialled
    }

    fn max(&self) -> Option<usize> {
        *lock(&self.limit)
    }

    fn send(&self, pieces: &[Bytes]) -> Sent {
        let mut queue = lock(&self.out.queue);
        if queue.closed {
            return Sent::Gone;
        }
        let max = self.max();
        if max.is_none_or(|max| pieces.iter().any(|piece| piece.len() > max)) {
            return Sent::TooLarge;
        }
        let lose = lock(&self.lose);
        for piece in pieces {
            let number = self.sent.fetch_add(1, Ordering::Relaxed);
            // Who sends a piece that is lost on the way does not hear of it.
            if !lose.as_ref().is_some_and(|lose| lose(number)) {
                queue.bytes += piece.len();
                queue.packets.push_back(piece.clone());
            }
        }
        drop(lose);
        let mut full = false;
        while queue.bytes > WAITING {
            let oldest = queue.packets.pop_front().map_or(0, |packet| packet.len());
            queue.bytes -= oldest;
            full = true;
        }
        drop(queue);
        self.out.filled.notify_one();
        Sent::Ok { full }
    }

    fn recv<'a>(&'a self, out: &'a mut Vec<Bytes>) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            loop {
                {
                    let mut queue = lock(&self.back.queue);
                    if !queue.packets.is_empty() {
                        queue.bytes = 0;
                        out.extend(queue.packets.drain(..));
                        return true;
                    }
                    if queue.closed {
                        return false;
                    }
                }
                self.back.filled.notified().await;
            }
        })
    }
}

impl Drop for MemDatagrams {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::time::Instant;

    use super::*;
    use crate::dial::Via;
    use crate::ended;

    fn facts() -> PeerFacts {
        PeerFacts {
            key: None,
            machine: "tower".to_owned(),
            system: None,
            hello: None,
            account: None,
            tools: String::new(),
            caps: Kind::ALL.map(|kind| kind.cap().to_owned()).to_vec(),
            label: None,
            path: PathInfo {
                via: Via::Direct,
                remote: "192.0.2.10:41414".to_owned(),
                interface: None,
                rtt_us: 500,
                avoided_open: false,
            },
            compress: true,
        }
    }

    fn tower() -> PeerRef {
        PeerRef {
            machine: "tower".to_owned(),
            system: None,
        }
    }

    /// Sends back what it gets, until the stream breaks.
    fn echo(_: Kind, mut io: StreamIo) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _ = tokio::io::copy(&mut io.recv, &mut io.send).await;
            let _ = io.send.shutdown().await;
        })
    }

    async fn open(dialer: &MemDialer, kind: Kind) -> Result<Opened, DialError> {
        dialer.open(&tower(), kind, Duration::from_secs(1)).await
    }

    #[tokio::test]
    async fn streams_reach_the_handler_until_they_are_refused() {
        let dialer = MemDialer::new(facts(), echo);
        let mut stream = open(&dialer, Kind::Rpc).await.unwrap();
        assert_eq!(stream.facts.machine, "tower");
        assert!(stream.datagrams.is_none());
        stream.io.send.write_all(b"hello").await.unwrap();
        stream.io.send.shutdown().await.unwrap();
        let mut back = Vec::new();
        stream.io.recv.read_to_end(&mut back).await.unwrap();
        assert_eq!(back, b"hello");

        dialer.refuse(Some(DialError::Busy));
        assert_eq!(open(&dialer, Kind::Rpc).await.unwrap_err(), DialError::Busy);
        dialer.refuse(None);
        open(&dialer, Kind::Rpc).await.unwrap();
        assert_eq!(dialer.opened(), 2);
        assert_eq!(dialer.path(&tower()).await, Some(facts().path));
    }

    #[tokio::test]
    async fn a_cut_and_a_program_that_is_gone_look_different() {
        for (cancel, expected) in [
            (false, Ended::connection(Code::Cut)),
            (true, Ended::stream(Code::Cancelled)),
        ] {
            let (told, far) = tokio::sync::oneshot::channel();
            let told = Mutex::new(Some(told));
            let dialer = MemDialer::new(facts(), move |_, io| {
                let told = lock(&told).take();
                Box::pin(async move {
                    // All of it, or the half that is not used would be dropped before.
                    let mut io = io;
                    let error = io.recv.read_to_end(&mut Vec::new()).await.unwrap_err();
                    let _ = told.unwrap().send(ended(&error).copied());
                })
            });
            let mut stream = open(&dialer, Kind::Hold).await.unwrap();
            stream.io.send.write_all(b"half").await.unwrap();
            if cancel {
                dialer.cancel_all();
            } else {
                dialer.cut_all();
            }
            assert_eq!(far.await.unwrap(), Some(expected));
            assert_eq!((&mut stream.io.broken).await, expected);
            let error = stream.io.recv.read_u8().await.unwrap_err();
            assert_eq!(ended(&error), Some(&expected));
            let error = stream.io.send.write_all(b"more").await.unwrap_err();
            assert_eq!(ended(&error), Some(&expected));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn bytes_take_as_long_as_they_should() {
        let dialer = MemDialer::new(facts(), echo);
        dialer.delay(Duration::from_millis(50));
        let mut stream = open(&dialer, Kind::Pipe).await.unwrap();
        let started = Instant::now();
        stream.io.send.write_all(b"x").await.unwrap();
        assert_eq!(stream.io.recv.read_u8().await.unwrap(), b'x');
        let took = started.elapsed();
        assert!(
            took >= Duration::from_millis(100) && took < Duration::from_millis(110),
            "{took:?}"
        );
        // What is under way when the network goes is lost.
        stream.io.send.write_all(b"y").await.unwrap();
        dialer.cut_all();
        assert!(stream.io.recv.read_u8().await.is_err());
    }

    #[tokio::test]
    async fn a_hint_wakes_who_waits_for_it() {
        let dialer = MemDialer::new(facts(), echo);
        let to = tower();
        let mut hint = dialer.hint(&to);
        assert!(futures_poll(&mut hint).await.is_none());
        dialer.hint_now();
        hint.await;
    }

    /// Polls once.
    async fn futures_poll<T>(future: &mut BoxFuture<'_, T>) -> Option<T> {
        tokio::select! {
            biased;
            done = future => Some(done),
            () = std::future::ready(()) => None,
        }
    }

    #[tokio::test]
    async fn datagrams_get_lost_and_are_limited() {
        let (near, far) = MemDialer::datagrams(4);
        assert!(near.dialled() && !far.dialled());
        assert_ne!(near.conn(), far.conn());
        let ok = Sent::Ok { full: false };
        let mut got = Vec::new();
        // One piece is too large, so none of them goes.
        let pieces = [&b"1234"[..], b"12345"].map(Bytes::from_static);
        assert_eq!(near.send(&pieces), Sent::TooLarge);
        assert_eq!(near.send(&pieces[..1]), ok);
        assert!(far.recv(&mut got).await);
        assert_eq!(got, [&b"1234"[..]]);
        got.clear();
        near.lose(|number| number % 2 == 1);
        assert_eq!(
            near.send(&[&b"a"[..], b"b", b"c"].map(Bytes::from_static)),
            ok
        );
        assert!(far.recv(&mut got).await);
        assert_eq!(got, [&b"a"[..], b"c"]);
        far.set_limit(Some(5));
        assert_eq!(near.max(), Some(5));
        assert_eq!(far.send(&pieces), ok);
        drop(far);
        got.clear();
        assert!(near.recv(&mut got).await);
        assert!(!near.recv(&mut got).await);
        assert_eq!(near.send(&[Bytes::from_static(b"d")]), Sent::Gone);
        assert_eq!(got.len(), 2);

        // Nobody reads: the newest megabyte stays.
        let (near, far) = MemDialer::datagrams(1024);
        for number in 0..2000u32 {
            let mut packet = vec![0; 1024];
            packet[..4].copy_from_slice(&number.to_be_bytes());
            let full = number >= 1024;
            assert_eq!(near.send(&[packet.into()]), Sent::Ok { full });
        }
        got.clear();
        assert!(far.recv(&mut got).await);
        assert_eq!(got.len(), 1024);
        assert_eq!(got[0][..4], 976u32.to_be_bytes());
    }

    #[tokio::test]
    async fn a_forward_gets_the_datagrams_of_its_connection() {
        let dialer = MemDialer::new(facts(), echo);
        assert!(matches!(
            open(&dialer, Kind::Dgram).await,
            Err(DialError::Unsupported { .. })
        ));
        let (near, _far) = MemDialer::datagrams(1200);
        dialer.carry(near.clone());
        let stream = open(&dialer, Kind::Dgram).await.unwrap();
        assert_eq!(stream.datagrams.unwrap().conn(), near.conn());
    }
}
