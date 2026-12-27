//! A service without a gateway behind it, to measure the server alone.
//!
//! `echo ADDRESS THREADS [per-core]`. `/p` echoes the body's length, `/spin` uses about 1 ms of CPU
//! for each 100 KB of body, as reading JSON would, and `/stream` sends 20 chunks.
//! A header `x-make: STATUS|ALIAS|NAME=VALUE|...` sets the response, whose body is then the route.
//! `CERT=FILE` serves TLS, and `LITELLM=1` turns on correlation headers and unversioned routes.
use bytes::Bytes;
use gw_http_server::{
    Config, Exchange, Server, Service, raise_descriptor_limit, stop_on_signals, tls,
};
use gw_types::{BoxFuture, HttpRequest};
use std::sync::Arc;
use std::time::Duration;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct Echo;

impl Service for Echo {
    fn call<'a>(&'a self, req: HttpRequest, out: &'a mut dyn Exchange) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Ok(body) = out.read_body(64 << 20).await else { return };
            let kind = vec![("content-type".to_owned(), "text/plain".to_owned())];
            if let Some(make) = req.header_values("x-make").next() {
                let make: String = make.iter().map(|b| char::from(*b)).collect();
                let mut parts = make.split('|');
                let status = parts.next().and_then(|s| s.parse().ok()).unwrap_or(200);
                if let Some(alias) = parts.next().filter(|a| !a.is_empty()) {
                    out.granted_alias(&alias.replace('~', " "));
                }
                let pairs = parts.filter_map(|p| p.split_once('='));
                let headers = pairs.map(|(n, v)| (n.to_owned(), v.to_owned())).collect();
                let route = Bytes::from(out.route().to_owned());
                let _ = out.buffered(status, headers, route).await;
                return;
            }
            match out.route() {
                "/spin" => {
                    let mut n = 1u64;
                    for b in body.iter() {
                        for _ in 0..10 {
                            n = n.wrapping_mul(6364136223846793005).wrapping_add(u64::from(*b));
                        }
                    }
                    std::hint::black_box(n);
                }
                "/stream" => {
                    let _ = out.start(200, kind).await;
                    for _ in 0..20 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        let _ = out.chunk(b"data: x\n\n").await;
                    }
                    let _ = out.end().await;
                    return;
                }
                _ => {}
            }
            let _ = out.buffered(200, kind, Bytes::from(body.len().to_string())).await;
        })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (address, threads) = (args[0].parse()?, args[1].parse()?);
    let per_core = args.get(2).is_some_and(|a| a == "per-core");
    raise_descriptor_limit();
    let mut config = Config { keep_alive: Duration::from_secs(600), ..Config::default() };
    config.head_timeout = config.keep_alive;
    config.litellm_correlation = std::env::var("LITELLM").is_ok();
    config.unversioned_routes = config.litellm_correlation;
    if let Ok(path) = std::env::var("CERT") {
        config.tls = Some(tls::load(path.as_ref(), None)?);
    }
    let mut workers: Vec<(_, Arc<dyn Service>)> = vec![];
    for _ in 0..if per_core { threads } else { 0 } {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        workers.push((runtime.handle().clone(), Arc::new(Echo)));
        std::thread::spawn(move || runtime.block_on(std::future::pending::<()>()));
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(if per_core { 1 } else { threads })
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let server = Server::bind(address, config)?;
        let stop = stop_on_signals()?;
        let report = if per_core {
            server.serve_per_core(workers, stop).await
        } else {
            server.serve(Arc::new(Echo), stop).await
        };
        println!("{report:?}");
        Ok(())
    })
}
