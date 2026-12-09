use std::net::{SocketAddr, ToSocketAddrs};

use stun_client_core::client::StunClient;
use stun_formats::{
    attributes::rfc8489::{ErrorCode, MappedAddress, XorMappedAddress},
    header::{MessageClass, TransactionId},
    message::Message,
};
use tokio::select;

use crate::config::AppConfig;

pub mod config;
pub mod errors;

pub async fn app_run<F>(config: AppConfig, stop: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    println!(
        "start with local address: [{}]:{}",
        config.local_addr, config.local_port
    );
    let local_addr = SocketAddr::new(config.local_addr, config.local_port);
    let remote_addrs = match config.server.to_socket_addrs() {
        Ok(addrs) => addrs,
        Err(err) => {
            eprintln!("error resolving server address: {}", err);
            std::process::exit(1);
        }
    };

    let client = StunClient::new(config.protocol, local_addr);
    let transaction_id = TransactionId::new_random();
    let binding_request = match Message::builder()
        .request()
        .binding()
        .transaction_id(transaction_id)
        .with_fingerprint()
        .build()
    {
        Ok(req) => req,
        Err(err) => {
            eprintln!("error building request: {}", err);
            return;
        }
    };

    let run_query = async {
        for remote in remote_addrs {
            tracing::debug!("trying server address: {}", remote);
            match client.request(remote, binding_request.clone()).await {
                Ok(done) => {
                    let response = done.response;
                    match response.message_class() {
                        MessageClass::SuccessResponse => {
                            let mapped = response
                                .get_attr::<XorMappedAddress>()
                                .and_then(Result::ok)
                                .map(|a| a.0)
                                .or_else(|| {
                                    response
                                        .get_attr::<MappedAddress>()
                                        .and_then(Result::ok)
                                        .map(|a| a.0)
                                });
                            if let Some(addr) = mapped {
                                tracing::info!(
                                    rtt_ms = ?done.rtt.map(|d| d.as_secs_f64() * 1000.0),
                                    "addr: [{}]:{}",
                                    addr.ip(),
                                    addr.port()
                                );
                                println!(
                                    "bind test success, mapped address: [{}]:{}",
                                    addr.ip(),
                                    addr.port()
                                );
                            }
                            return;
                        }
                        MessageClass::ErrorResponse => {
                            if let Some(Ok(error_code)) = response.get_attr::<ErrorCode>() {
                                eprintln!(
                                    "error_code: {}, reason: {}",
                                    error_code.code, error_code.reason
                                );
                            }
                            return;
                        }
                        _ => {
                            eprintln!("got unexpected response: {:?}", response);
                            return;
                        }
                    }
                }
                Err(err) => {
                    tracing::error!("error requesting server {}: {}, trying next", remote, err);
                }
            }
        }
        eprintln!("failed to query any server address");
    };

    select! {
        _ = run_query => {}
        _ = stop => {}
    }
}
