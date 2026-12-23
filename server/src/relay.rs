//! I/O dispatch: turn registry [`Action`]s into UDP sends.
//!
//! Pure registry logic lives in [`crate::room`]; this module only encodes
//! server frames and forwards datagrams.

use tokio::net::UdpSocket;
use tonaria_protocol::encode_frame;

use crate::room::Action;

/// Encode and send every action; send failures are logged and skipped.
pub async fn dispatch(socket: &UdpSocket, actions: Vec<Action>) {
    for action in actions {
        match action {
            Action::ServerFrame(frame) => {
                let Ok(bytes) = encode_frame(&frame.frame, frame.header_session, frame.seq, 0)
                else {
                    continue;
                };
                for addr in frame.to_addrs {
                    if let Err(err) = socket.send_to(&bytes, addr).await {
                        eprintln!("send to {addr} failed: {err}");
                    }
                }
            }
            Action::RelayRaw { recipients, bytes } => {
                for addr in recipients {
                    if let Err(err) = socket.send_to(&bytes, addr).await {
                        eprintln!("relay to {addr} failed: {err}");
                    }
                }
            }
        }
    }
}
