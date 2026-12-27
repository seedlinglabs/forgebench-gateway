//! Stage 0 of the migration: every request goes to the Python gateway.
//!
//! `front ADDRESS SOCKET [THREADS]`
use gw_http_server::{Bridge, Config, Exchange, Server, Service, stop_on_signals};
use gw_types::{BoxFuture, HttpRequest};
use std::sync::Arc;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct Front(Bridge);

impl Service for Front {
    fn call<'a>(&'a self, req: HttpRequest, out: &'a mut dyn Exchange) -> BoxFuture<'a, ()> {
        Box::pin(async move { self.0.forward(&req, out).await })
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [address, socket, threads @ ..] = &args[..] else { return Err("ADDRESS SOCKET".into()) };
    let front = Arc::new(Front(Bridge::new(socket.into(), None)?));
    let threads = threads.first().map_or(Ok(4), |n| n.parse())?;
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(threads).enable_all().build()?;
    runtime.block_on(async {
        // Python knows best whether it is ready.
        let config = Config { health_routes: false, ..Config::default() };
        let server = Server::bind(address.parse()?, config)?;
        server.serve(front, stop_on_signals()?).await;
        Ok(())
    })
}
