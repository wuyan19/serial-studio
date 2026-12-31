use super::{access_http, to_json, AppState, ClientMsg, Grant, Message, OutFrame, ServerMsg};
use super::{Arc, SessionId};
use bytes::Bytes;
use ss_core::manager::WriteReceipt;
use std::collections::{HashMap, VecDeque};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

const MAX_BATCH: usize = 64 * 1024;
const MAX_PENDING: usize = 256;
const MAX_BYTES: usize = 1024 * 1024;

struct Write {
    port: String,
    req: Option<u64>,
    ack: bool,
    data: Bytes,
}

enum Request {
    Control(Box<ClientMsg>),
    Invalid(OutFrame),
    Input(Write),
}

fn error(message: String, port: Option<String>, req: Option<u64>) -> OutFrame {
    to_json(ServerMsg::Error {
        message,
        port,
        req,
        ssh: None,
    })
}

fn decode(message: Message) -> Result<Request, OutFrame> {
    let write = match message {
        Message::Binary(frame) => {
            let frame = Bytes::from(frame);
            let (port, req, data) = crate::protocol::parse_write_frame(&frame)
                .ok_or_else(|| error("无效的二进制写入帧".into(), None, None))?;
            Write {
                port: port.into(),
                req,
                ack: req.is_some(),
                data: frame.slice_ref(data),
            }
        }
        Message::Text(text) => {
            let msg = serde_json::from_str(&text)
                .map_err(|e| error(format!("指令解析失败: {e}"), None, None))?;
            let ClientMsg::Write {
                port,
                req,
                data,
                encoding,
            } = msg
            else {
                return Ok(Request::Control(Box::new(msg)));
            };
            let data = match encoding.as_str() {
                "hex" => hex::decode(data.trim())
                    .map_err(|e| error(format!("hex 解码失败: {e}"), Some(port.clone()), req))?,
                "text" => data.into_bytes(),
                _ => return Err(error(format!("不支持的编码: {encoding}"), Some(port), req)),
            };
            Write {
                port,
                req,
                ack: true,
                data: data.into(),
            }
        }
        _ => unreachable!(),
    };
    Ok(Request::Input(write))
}

struct Context {
    state: AppState,
    grant: Grant,
    tx: mpsc::Sender<OutFrame>,
    session: SessionId,
    show_locked: bool,
}

struct Completed {
    key: Option<String>,
    pending: Option<(WriteReceipt, Vec<Write>)>,
    count: usize,
    bytes: usize,
}

pub(super) struct Commands {
    context: Arc<Context>,
    queues: HashMap<String, VecDeque<Request>>,
    running: JoinSet<Completed>,
    count: usize,
    bytes: usize,
}

impl Commands {
    pub(super) fn new(
        state: AppState,
        grant: Grant,
        tx: mpsc::Sender<OutFrame>,
        session: SessionId,
        show_locked: bool,
    ) -> Self {
        Self {
            context: Arc::new(Context {
                state,
                grant,
                tx,
                session,
                show_locked,
            }),
            queues: HashMap::new(),
            running: JoinSet::new(),
            count: 0,
            bytes: 0,
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.running.len() < 64 && self.count < MAX_PENDING && self.bytes < MAX_BYTES
    }

    pub(super) fn busy(&self) -> bool {
        !self.running.is_empty()
    }

    pub(super) fn push(&mut self, message: Message) {
        let request = decode(message).unwrap_or_else(Request::Invalid);
        self.count += 1;
        let port = match &request {
            Request::Input(input) => {
                self.bytes += input.data.len() + input.port.len();
                Some(&input.port)
            }
            Request::Invalid(_) => None,
            Request::Control(msg) => match &**msg {
                ClientMsg::Open { port, .. } | ClientMsg::Close { port, .. } => Some(port),
                _ => None,
            },
        };
        let key = port.map(|port| self.context.state.manager.canon_key(port));
        if let Some(key) = &key {
            if let Some(queue) = self.queues.get_mut(key) {
                queue.push_back(request);
                return;
            }
            self.queues.insert(key.clone(), VecDeque::new());
        }
        self.start(key, request);
    }

    pub(super) async fn advance(&mut self) -> bool {
        let Some(Ok(done)) = self.running.join_next().await else {
            return false;
        };
        let Completed {
            key,
            pending,
            count,
            bytes,
        } = done;
        if let Some((receipt, batch)) = pending {
            let ctx = self.context.clone();
            self.running.spawn(async move {
                ctx.finish(receipt, batch).await;
                Completed {
                    key: None,
                    pending: None,
                    count,
                    bytes,
                }
            });
        } else {
            self.count -= count;
            self.bytes -= bytes;
        }
        if let Some(key) = key {
            if let Some(next) = self.queues.get_mut(&key).unwrap().pop_front() {
                self.start(Some(key), next);
            } else {
                self.queues.remove(&key);
            }
        }
        true
    }

    fn start(&mut self, key: Option<String>, request: Request) {
        let ctx = self.context.clone();
        match request {
            Request::Invalid(error) => {
                self.running.spawn(async move {
                    let _ = ctx.tx.send(error).await;
                    Completed {
                        key,
                        pending: None,
                        count: 1,
                        bytes: 0,
                    }
                });
            }
            Request::Control(msg) => {
                self.running.spawn(async move {
                    super::handle_client_msg(
                        *msg,
                        &ctx.state,
                        &ctx.tx,
                        ctx.session,
                        &ctx.grant,
                        ctx.show_locked,
                    )
                    .await;
                    Completed {
                        key,
                        pending: None,
                        count: 1,
                        bytes: 0,
                    }
                });
            }
            Request::Input(first) => {
                let key = key.unwrap();
                let queue = self.queues.get_mut(&key).unwrap();
                let mut size = first.data.len();
                let mut batch = vec![first];
                while let Some(Request::Input(next)) = queue.front() {
                    if size + next.data.len() > MAX_BATCH {
                        break;
                    }
                    size += next.data.len();
                    let Some(Request::Input(next)) = queue.pop_front() else {
                        unreachable!()
                    };
                    batch.push(next);
                }
                self.running.spawn(async move {
                    let count = batch.len();
                    let bytes = size + batch.iter().map(|input| input.port.len()).sum::<usize>();
                    let pending = ctx.write(&key, batch, size).await;
                    Completed {
                        key: Some(key),
                        pending,
                        count,
                        bytes,
                    }
                });
            }
        }
    }

    pub(super) async fn shutdown(&mut self) {
        self.running.shutdown().await;
        self.queues.clear();
    }
}

impl Context {
    async fn write(
        &self,
        key: &str,
        batch: Vec<Write>,
        size: usize,
    ) -> Option<(WriteReceipt, Vec<Write>)> {
        if !self.grant.current(&self.state) {
            return None;
        }
        if access_http::blocked_port(&self.state, &self.grant, key) {
            for input in batch {
                let _ = self
                    .tx
                    .send(error(
                        "此连接需要授权，或仅允许在本机使用".into(),
                        Some(input.port),
                        input.req,
                    ))
                    .await;
            }
            return None;
        }
        self.grant.authenticated(&self.state, true);
        let data = if batch.len() == 1 {
            batch[0].data.clone()
        } else {
            let mut data = Vec::with_capacity(size);
            for input in &batch {
                data.extend_from_slice(&input.data);
            }
            data.into()
        };
        let acknowledge = async {
            for input in batch.iter().filter(|input| input.ack) {
                let len = input.data.len();
                if self
                    .tx
                    .send(to_json(ServerMsg::Ok {
                        message: format!("accepted {len} bytes"),
                        port: Some(input.port.clone()),
                        req: input.req,
                    }))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        };
        let (_, result) = tokio::join!(
            acknowledge,
            self.state.manager.enqueue_write_canonical(key.into(), data)
        );
        match result {
            Ok(receipt) if receipt.pipelined => return Some((receipt, batch)),
            Ok(receipt) => self.finish(receipt, batch).await,
            Err(e) => self.report(batch, e).await,
        }
        None
    }

    async fn finish(&self, receipt: WriteReceipt, batch: Vec<Write>) {
        if let Err(e) = receipt.finish().await {
            self.report(batch, e).await;
        }
    }

    async fn report(&self, batch: Vec<Write>, e: ss_core::SerialError) {
        for input in batch {
            let _ = self
                .tx
                .send(error(e.to_string(), Some(input.port), input.req))
                .await;
        }
    }
}
