//! Load for the measurements in README.md.
//!
//! `load many ADDRESS PID COUNT ROUNDS`: hold COUNT connections, use them, close them, and watch
//! the descriptors and memory of process PID.
//! `load rate ADDRESS PER_SECOND SECONDS CONNECTIONS PATH[=BYTES[@SHARE]]...`: open loop, latency
//! from the planned start of each request.
use rand::Rng;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::{Instant, sleep, sleep_until};

type Outcome<T> = Result<T, Box<dyn Error + Send + Sync>>;

fn main() -> Outcome<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let threads = std::env::var("THREADS").map_or(Ok(3), |n| n.parse())?;
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_all().build()?;
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words[..] {
        ["many", address, pid, count, rounds] => {
            runtime.block_on(many(address.parse()?, pid, count.parse()?, rounds.parse()?))
        }
        ["rate", address, rate, seconds, connections, ref paths @ ..] => runtime.block_on(at_rate(
            address.parse()?,
            rate.parse()?,
            seconds.parse()?,
            connections.parse()?,
            paths,
        )),
        _ => Err("see the comment at the top of the file".into()),
    }
}

/// Spread over 127.0.0.1 to .8, since one address has only some 28,000 free ports.
async fn connect(to: SocketAddr, i: usize) -> Outcome<TcpStream> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(([127, 0, 0, 1 + (i % 8) as u8], 0).into())?;
    let stream = socket.connect(to).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Read one response with a `content-length` or in chunks.
async fn answer(s: &mut TcpStream, buf: &mut Vec<u8>) -> Outcome<()> {
    buf.clear();
    loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(&buf[..i])?;
            if !head.starts_with("HTTP/1.1 200") {
                return Err(head.lines().next().unwrap_or("").into());
            }
            let length = head.lines().find_map(|l| l.strip_prefix("content-length: "));
            if match length {
                Some(n) => buf.len() >= i + 4 + n.parse::<usize>()?,
                None => buf.ends_with(b"0\r\n\r\n"),
            } {
                return Ok(());
            }
        }
        if s.read_buf(buf).await? == 0 {
            return Err("closed".into());
        }
    }
}

fn request(path: &str, body: usize) -> Vec<u8> {
    let mut raw =
        format!("POST {path} HTTP/1.1\r\nhost: t\r\ncontent-length: {body}\r\n\r\n").into_bytes();
    raw.resize(raw.len() + body, b'x');
    raw
}

/// Descriptors, resident KiB and used CPU ticks of a process.
fn process(pid: &str) -> Outcome<(usize, usize, u64)> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    let rss = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap_or("0");
    let rss = rss.split_whitespace().next().unwrap_or("0").parse()?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let fields: Vec<&str> = stat.rsplit_once(')').map_or("", |s| s.1).split_whitespace().collect();
    let ticks = fields[11].parse::<u64>()? + fields[12].parse::<u64>()?;
    Ok((std::fs::read_dir(format!("/proc/{pid}/fd"))?.count(), rss, ticks))
}

async fn many(to: SocketAddr, pid: &str, count: usize, rounds: usize) -> Outcome<()> {
    let show = |what: &str| {
        let (fds, rss, ticks) = process(pid)?;
        println!("{what:34} {fds:7} descriptors {:6} MiB {:8} ms CPU", rss >> 10, ticks * 10);
        Outcome::Ok(())
    };
    show("before")?;
    let raw: Arc<Vec<u8>> = request("/p", 100).into();
    for round in 1..=rounds {
        let start = Instant::now();
        let places = Arc::new(Semaphore::new(500));
        let tasks: Vec<_> = (0..count)
            .map(|i| {
                let (raw, places) = (raw.clone(), places.clone());
                tokio::spawn(async move {
                    let _place = places.acquire_owned().await?;
                    let mut s = connect(to, i).await?;
                    // Every fourth stays silent, every fourth stops inside a head.
                    match i % 4 {
                        0 => {}
                        1 => s.write_all(b"POST /p HTTP/1.1\r\nhost:").await?,
                        _ => {
                            s.write_all(&raw).await?;
                            answer(&mut s, &mut Vec::new()).await?;
                        }
                    }
                    Outcome::Ok(s)
                })
            })
            .collect();
        let mut open = Vec::with_capacity(count);
        for task in tasks {
            open.push(task.await??);
        }
        show(&format!("round {round}: open after {:.1} s", start.elapsed().as_secs_f64()))?;
        // Idle connections still work.
        let mut buf = vec![];
        let start = Instant::now();
        for i in (2..count).step_by((count / 2000).max(1) | 1).filter(|i| i % 4 > 1) {
            open[i].write_all(&raw).await?;
            answer(&mut open[i], &mut buf).await?;
        }
        println!("  a sample of idle ones answered in {:.2} s", start.elapsed().as_secs_f64());
        // One in 16 closes properly and leaves its port waiting. The others reset.
        for (i, s) in open.into_iter().enumerate() {
            if i % 16 != 0 {
                s.set_zero_linger()?;
            }
        }
        sleep(Duration::from_secs(2)).await;
        show(&format!("round {round}: closed"))?;
    }
    Ok(())
}

async fn at_rate(
    to: SocketAddr,
    rate: f64,
    seconds: f64,
    connections: usize,
    paths: &[&str],
) -> Outcome<()> {
    let mut kinds = vec![];
    for path in paths {
        let (path, share) = path.split_once('@').unwrap_or((path, "1"));
        let (path, bytes) = path.split_once('=').unwrap_or((path, "0"));
        kinds.push((request(path, bytes.parse()?), share.parse::<f64>()?));
    }
    let kinds = Arc::new(kinds);
    let mut idle = vec![];
    let (give, mut take) = mpsc::unbounded_channel();
    for i in 0..connections {
        idle.push(connect(to, i).await?);
    }
    let start = Instant::now() + Duration::from_millis(50);
    let total = (rate * seconds) as usize;
    let mut tasks = Vec::with_capacity(total);
    for i in 0..total {
        let at = start + Duration::from_secs_f64(i as f64 / rate);
        sleep_until(at).await;
        while let Ok(s) = take.try_recv() {
            idle.push(s);
        }
        let mut rng = rand::rng();
        let mut s = if idle.is_empty() {
            take.recv().await.ok_or("no connections")?
        } else {
            // A random one, so that no thread of the server is favoured.
            idle.swap_remove(rng.random_range(0..idle.len()))
        };
        let mut left = rng.random::<f64>() * kinds.iter().map(|k| k.1).sum::<f64>();
        let kind = kinds.iter().position(|k| {
            left -= k.1;
            left < 0.0
        });
        let (kind, kinds, give) = (kind.unwrap_or(0), kinds.clone(), give.clone());
        tasks.push(tokio::spawn(async move {
            s.write_all(&kinds[kind].0).await?;
            answer(&mut s, &mut Vec::with_capacity(8 << 10)).await?;
            let took = at.elapsed().as_secs_f64() * 1e3;
            let _ = give.send(s);
            Outcome::Ok((kind, at > start + Duration::from_secs(1), took))
        }));
    }
    let mut times = vec![vec![]; paths.len()];
    for task in tasks {
        let (kind, counts, took) = task.await??;
        if counts {
            times[kind].push(took);
        }
    }
    for (path, mut t) in paths.iter().zip(times) {
        t.sort_by(f64::total_cmp);
        let p = |q: f64| t.get((t.len() as f64 * q) as usize).copied().unwrap_or(f64::NAN);
        println!(
            "{path:20} n {:6}  p50 {:6.3}  p90 {:6.3}  p99 {:6.3}  p99.9 {:7.3}  max {:7.3} ms",
            t.len(),
            p(0.5),
            p(0.9),
            p(0.99),
            p(0.999),
            p(1.0 - 1e-9)
        );
    }
    Ok(())
}
