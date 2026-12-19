mod avl;
mod buffer;
mod hash;
mod key;
mod metrics;
mod min_heap;
mod operation;
mod poll;
mod protocol;
mod route;
mod signal;
mod snapshot;
mod threadpool;
mod zset;

use std::{
    collections::{HashMap, VecDeque},
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::fd::{AsRawFd, RawFd},
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use poll::PollFd;

use crate::{
    buffer::{Buffer, response_end, response_start},
    hash::HMap,
    key::TTLEntry,
    metrics::{Metrics, serve_metrics_request},
    min_heap::MinHeap,
    poll::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, poll_fds},
    signal::SHUTDOWN,
    snapshot::{load_snapshot, save_snapshot},
    threadpool::{ThreadPool, drop_value},
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_POLL_SLEEP_MS: u128 = 60 * 60 * 1000;

struct Client {
    stream: TcpStream,
    output_buffer: Buffer,
    input_buffer: Buffer,
    last_active: Instant,
}

impl Client {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            output_buffer: Buffer::new(),
            input_buffer: Buffer::new(),
            last_active: Instant::now(),
        }
    }
    fn try_write(&mut self) -> bool {
        match self.stream.write(self.output_buffer.data()) {
            Ok(n) => {
                self.output_buffer.consume(n);
            }
            Err(e) => {
                if e.kind() != ErrorKind::WouldBlock && e.kind() != ErrorKind::Interrupted {
                    return true;
                }
            }
        }
        false
    }
}

fn main() -> std::io::Result<()> {
    let bind_address =
        std::env::var("REDIS_RS_BIND").unwrap_or_else(|_| "127.0.0.1:6969".to_string());
    let metrics_bind_address =
        std::env::var("REDIS_RS_METRICS_BIND").unwrap_or_else(|_| "127.0.0.1:9001".to_string());
    let (mut read_wake, _write_wake) = signal::setup()?;
    let mut connection_map: HashMap<RawFd, Client> = HashMap::new();
    let mut idles: VecDeque<(Instant, RawFd)> = VecDeque::new();
    let thread_pool = ThreadPool::new(5);
    let data_dir = std::env::var("REDIS_RS_DATA_DIR").unwrap_or_else(|_| ".".to_string());
    let snapshot_path = std::path::Path::new(&data_dir).join("dump.rrdb");
    let mut metrics = Metrics::new();
    let (mut store, mut ttl_entries) = match load_snapshot(&snapshot_path)? {
        Some(loaded) => {
            eprintln!(
                "loaded {} keys from {}",
                loaded.0.len(),
                snapshot_path.display()
            );
            loaded
        }
        None => {
            eprintln!("no snapshot at {}, starting empty", snapshot_path.display());
            (HMap::new(4), MinHeap::new())
        }
    };
    let listener = TcpListener::bind(&bind_address)?;
    let metrics_listener = TcpListener::bind(&metrics_bind_address)?;

    eprintln!("Server is listening on: {bind_address}");
    listener.set_nonblocking(true)?;
    metrics_listener.set_nonblocking(true)?;
    let listener_fd = listener.as_raw_fd();
    let metrics_listener_fd = metrics_listener.as_raw_fd();
    eprintln!("Metrics are served on: {metrics_bind_address}");

    loop {
        if SHUTDOWN.load(Ordering::SeqCst) {
            eprintln!("shutting down");
            break;
        }

        let mut fds: Vec<PollFd> = vec![
            PollFd {
                fd: listener_fd,
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: read_wake.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: metrics_listener_fd,
                events: POLLIN,
                revents: 0,
            },
        ];

        for (key, client) in connection_map.iter() {
            let events: i16 = if !client.output_buffer.is_empty() {
                POLLOUT
            } else {
                POLLIN
            };
            fds.push(PollFd {
                fd: *key,
                events,
                revents: 0,
            });
        }
        match poll_fds(&mut fds, next_timeout_ms(&idles, &ttl_entries)) {
            Ok(_) => {}
            Err(e) => {
                if e.kind() != std::io::ErrorKind::Interrupted {
                    eprintln!("Err occured while  calling poll: {e}");
                }

                continue;
            }
        }

        if fds[0].revents & POLLIN != 0 {
            accept_connection(&listener, &mut idles, &mut metrics, &mut connection_map)
        }
        if fds[1].revents & POLLIN != 0 {
            let mut buffer = [0u8; 16];
            loop {
                match read_wake.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }

        if fds[2].revents & POLLIN != 0 {
            loop {
                match metrics_listener.accept() {
                    Ok((stream, address)) => {
                        eprintln!("metrics request from {address}");
                        if let Err(e) = serve_metrics_request(
                            stream,
                            connection_map.len(),
                            store.len(),
                            &metrics,
                        ) {
                            eprintln!("metrics request from {address} failed: {e}");
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => {
                        eprintln!("metrics accept error: {e}");
                        break;
                    }
                }
            }
        }

        for entry in &fds[3..] {
            handle_events(
                entry,
                &mut idles,
                &mut connection_map,
                &mut ttl_entries,
                &mut store,
                &snapshot_path,
                &mut metrics,
                &thread_pool,
            )
        }
        process_timers(
            &mut idles,
            &mut store,
            &mut ttl_entries,
            &mut connection_map,
            &mut metrics,
            &thread_pool,
        );
    }
    match save_snapshot(&store, &snapshot_path) {
        Ok(()) => {
            eprintln!("saved {} keys to {}", store.len(), snapshot_path.display());
            metrics.record_save(true);
        }
        Err(e) => {
            eprintln!("failed to save snapshot: {e}");
            metrics.record_save(false);
        }
    }
    Ok(())
}

fn accept_connection(
    listener: &TcpListener,
    idles: &mut VecDeque<(Instant, RawFd)>,
    metrics: &mut Metrics,
    connection_map: &mut HashMap<RawFd, Client>,
) {
    loop {
        match listener.accept() {
            Ok((stream, address)) => {
                eprintln!("Client with addr: {address} connected");
                metrics.record_connection();
                if let Err(err) = stream.set_nonblocking(true) {
                    eprintln!("Error occured while setting non blocking stream: {err}");
                    continue;
                };
                let client = Client::new(stream);
                let client_fd = client.stream.as_raw_fd();
                idles.push_back((client.last_active, client_fd));
                connection_map.insert(client_fd, client);
            }
            Err(e) => {
                if e.kind() != ErrorKind::WouldBlock {
                    eprintln!("Error occured: {e}");
                }
                break;
            }
        }
    }
}

fn handle_events(
    entry: &PollFd,
    idles: &mut VecDeque<(Instant, RawFd)>,
    connection_map: &mut HashMap<RawFd, Client>,
    ttl_entries: &mut MinHeap<TTLEntry>,
    store: &mut HMap,
    snapshot_path: &Path,
    metrics: &mut Metrics,
    thread_pool: &ThreadPool,
) {
    if entry.revents & POLLIN != 0
        && let Some(client) = connection_map.get_mut(&entry.fd)
    {
        let mut buffer = [0u8; 1024];
        let mut close = false;
        client.last_active = Instant::now();
        idles.push_back((client.last_active, entry.fd));
        match client.stream.read(&mut buffer) {
            Ok(val) => {
                if val == 0 {
                    connection_map.remove(&entry.fd);
                } else {
                    client.input_buffer.append(&buffer[..val]);
                    loop {
                        if client.input_buffer.len() < 4 {
                            break;
                        }
                        let length =
                            u32::from_le_bytes(client.input_buffer.data()[..4].try_into().unwrap())
                                as usize;
                        if length > buffer::MAX_SIZE {
                            close = true;
                            break;
                        }
                        if client.input_buffer.len() >= 4 + length {
                            handle_request(
                                client,
                                length,
                                ttl_entries,
                                store,
                                snapshot_path,
                                metrics,
                                thread_pool,
                            );
                        } else {
                            break;
                        }
                    }
                    if !close && !client.output_buffer.is_empty() {
                        close = client.try_write();
                    }
                }
            }
            Err(err) => {
                if err.kind() != ErrorKind::WouldBlock && err.kind() != ErrorKind::Interrupted {
                    connection_map.remove(&entry.fd);
                }
            }
        }
        if close {
            connection_map.remove(&entry.fd);
        }
    }

    if entry.revents & POLLOUT != 0
        && let Some(client) = connection_map.get_mut(&entry.fd)
        && client.try_write()
    {
        connection_map.remove(&entry.fd);
    }

    if entry.revents & (POLLERR | POLLHUP | POLLNVAL) != 0 {
        connection_map.remove(&entry.fd);
    }
}

fn parse_client_request(mut request_buffer: &[u8]) -> std::io::Result<Vec<Vec<u8>>> {
    let mut result: Vec<Vec<u8>> = vec![];
    let mut buffer = [0u8; 4];
    request_buffer.read_exact(&mut buffer)?;
    let nstr = u32::from_le_bytes(buffer) as usize;
    if nstr > 200_000 {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "nstr value is too big should be less than 200_000",
        ));
    }
    for _ in 0..nstr {
        request_buffer.read_exact(&mut buffer)?;
        let length = u32::from_le_bytes(buffer) as usize;
        if length > request_buffer.len() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "string length exceeds payload",
            ));
        }
        let mut buf = vec![0u8; length];
        request_buffer.read_exact(&mut buf)?;
        result.push(buf);
    }
    if !request_buffer.is_empty() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "buffer is not empty nstr is wrong",
        ));
    }

    Ok(result)
}

fn handle_request(
    client: &mut Client,
    length: usize,
    ttl_entries: &mut MinHeap<TTLEntry>,
    store: &mut HMap,
    snapshot_path: &Path,
    metrics: &mut Metrics,
    thread_pool: &ThreadPool,
) {
    let header = response_start(&mut client.output_buffer);
    process_request(
        &client.input_buffer.data()[4..4 + length],
        &mut client.output_buffer,
        ttl_entries,
        store,
        snapshot_path,
        metrics,
        thread_pool,
    );
    response_end(&mut client.output_buffer, header);
    client.input_buffer.consume(4 + length);
}

fn process_request(
    payload: &[u8],
    out: &mut Buffer,
    ttl_entries: &mut MinHeap<TTLEntry>,
    store: &mut HMap,
    snapshot_path: &Path,
    metrics: &mut Metrics,
    thread_pool: &ThreadPool,
) {
    let args = match parse_client_request(payload) {
        Ok(args) => args,
        Err(e) => {
            metrics.record_error();
            protocol::out_error(out, protocol::ERR_UNKNOWN, e.to_string().as_bytes());
            return;
        }
    };
    let cmd = match operation::parse_command(args) {
        Ok(cmd) => cmd,
        Err(e) => {
            metrics.record_error();
            protocol::out_error(out, protocol::ERR_UNKNOWN, e.to_string().as_bytes());
            return;
        }
    };
    metrics.record_command(&cmd);
    operation::execute(
        out,
        cmd,
        ttl_entries,
        store,
        snapshot_path,
        metrics,
        thread_pool,
    );
}

fn next_timeout_ms(idles: &VecDeque<(Instant, RawFd)>, ttl_entries: &MinHeap<TTLEntry>) -> i32 {
    let idle_deadline = idles.front().map(|&(t, _)| t + IDLE_TIMEOUT);
    let ttl_deadline = ttl_entries.peek().map(|e| e.deadline);
    let soonest = match (idle_deadline, ttl_deadline) {
        (None, None) => return -1,
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (Some(a), Some(b)) => a.min(b),
    };
    let now = Instant::now();
    if soonest <= now {
        0
    } else {
        (soonest - now).as_millis().min(MAX_POLL_SLEEP_MS) as i32 + 1
    }
}

fn process_timers(
    idles: &mut VecDeque<(Instant, RawFd)>,
    store: &mut HMap,
    ttl_entries: &mut MinHeap<TTLEntry>,
    connection_map: &mut HashMap<RawFd, Client>,
    metrics: &mut Metrics,
    thread_pool: &ThreadPool,
) {
    let now = Instant::now();
    while let Some(&(t, fd)) = idles.front() {
        if t + IDLE_TIMEOUT > now {
            break;
        }
        idles.pop_front();
        let still_idle = connection_map.get(&fd).is_some_and(|c| c.last_active == t);
        if still_idle {
            eprintln!("closing idle connection {fd}");
            connection_map.remove(&fd);
        }
    }
    loop {
        let top = ttl_entries.peek();
        match top {
            None => break,
            Some(entry) if entry.deadline > now => break,
            Some(_) => {
                let val = ttl_entries.delete().unwrap();
                let current = store
                    .look_up_node(&val.key)
                    .is_some_and(|n| n.deadline == Some(val.deadline));
                if current {
                    if let Some(value) = store.remove(&val.key) {
                        metrics.record_expired_key();
                        drop_value(value, thread_pool);
                    }
                    eprintln!("Key: {} expired", String::from_utf8_lossy(&val.key));
                }
            }
        }
    }
}
