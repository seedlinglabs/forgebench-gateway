//! Serve a `Handler` from INTERFACES.md, which gets the whole body with the request.
use crate::routes;
use crate::types::{Exchange, Service};
use gw_types::{BoxFuture, Handler, HttpRequest};

/// Reads the body before it calls the handler. Handlers that check a credential first should
/// implement [`Service`] instead, so that strangers can't fill the memory.
#[derive(Clone, Copy, Debug)]
pub struct WholeBody<H> {
    /// The application.
    pub handler: H,
    /// Longest body in bytes. Beyond it: 413.
    pub limit: u64,
}

impl<H: Handler + 'static> Service for WholeBody<H> {
    fn call<'a>(
        &'a self,
        mut req: HttpRequest,
        exchange: &'a mut dyn Exchange,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            match exchange.read_body(self.limit).await {
                Ok(body) => {
                    req.body = body;
                    self.handler.handle(req, exchange).await;
                }
                Err(e) => refuse_body(exchange, e).await,
            }
        })
    }
}

/// Answer a body that could not be read, in the format of the route's clients.
pub async fn refuse_body(exchange: &mut dyn Exchange, error: crate::BodyError) {
    if let Some((status, message)) = error.refusal() {
        let refusal = routes::refusal(status, message, routes::is_messages(exchange.route()));
        let _ = exchange.buffered(refusal.status, refusal.headers, refusal.body).await;
    }
}
