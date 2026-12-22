use crate::domain::{ClientDomain, ClientDomainConfig};
use crate::pane::ClientPane;
use anyhow::{anyhow, bail, Context};
use async_ossl::AsyncSslStream;
use async_trait::async_trait;
use codec::*;
use config::{configuration, SshDomain, TlsDomainClient, UnixDomain, UnixTarget};
use filedescriptor::FileDescriptor;
use futures::FutureExt;
use mux::client::{ClientId, ClientViewId};
use mux::connui::ConnectionUI;
use mux::domain::DomainId;
use mux::pane::PaneId;
use mux::ssh::ssh_connect_with_ui;
use mux::Mux;
use openssl::ssl::{SslConnector, SslFiletype, SslMethod};
use openssl::x509::X509;
use portable_pty::Child;
use smol::channel::{bounded, unbounded, Receiver, Sender, TryRecvError};
use smol::prelude::*;
use smol::{block_on, Async};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::{Read, Write};
use std::marker::Unpin;
use std::net::TcpStream;
#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::io::{AsRawSocket, AsSocket, BorrowedSocket, RawSocket};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use thiserror::Error;
use wakterm_uds::UnixStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VersionProbeStep {
    GetCodecVersion,
    SetClientId,
}

impl std::fmt::Display for VersionProbeStep {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(match self {
            Self::GetCodecVersion => "GetCodecVersion",
            Self::SetClientId => "SetClientId",
        })
    }
}

impl VersionProbeStep {
    fn progress_message(self) -> Option<&'static str> {
        match self {
            Self::GetCodecVersion => None,
            Self::SetClientId => None,
        }
    }

    fn timeout_message(self) -> &'static str {
        match self {
            Self::GetCodecVersion => {
                "Timed out while waiting for the server version response. \
                 This may be due to network connectivity issues."
            }
            Self::SetClientId => {
                "Timed out while waiting for the server to acknowledge client registration \
                 after the version check succeeded. This usually means the SSH/proxy \
                 connection stalled after the server version reply."
            }
        }
    }

    fn decode_mismatch_context(self) -> &'static str {
        match self {
            Self::GetCodecVersion => {
                "While asking the server for its version, the protocol reply could not be decoded"
            }
            Self::SetClientId => {
                "While registering the client with the server, the protocol reply could not be decoded"
            }
        }
    }

    fn generic_error_context(self) -> &'static str {
        match self {
            Self::GetCodecVersion => "while being asked for its version",
            Self::SetClientId => "while acknowledging client registration",
        }
    }
}

#[derive(Error, Debug)]
#[error("Timeout while waiting for {step}")]
struct VersionProbeTimeout {
    step: VersionProbeStep,
}

#[derive(Error, Debug)]
#[error("Version probe step: {step}")]
struct VersionProbeStepMarker {
    step: VersionProbeStep,
}

#[derive(Error, Debug)]
#[error("ChannelSendError")]
struct ChannelSendError;

pub(crate) enum ReaderMessage {
    SendPdu {
        pdu: Pdu,
        promise: Sender<anyhow::Result<Pdu>>,
    },
    SendPduNoWait {
        pdu: Pdu,
    },
    Readable,
}

#[derive(Clone)]
pub struct Client {
    sender: Sender<ReaderMessage>,
    local_domain_id: Option<DomainId>,
    pub client_id: ClientId,
    pub view_id: ClientViewId,
    client_domain_config: ClientDomainConfig,
    pub is_reconnectable: bool,
    pub is_local: bool,
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[error(
    "Please install the same version of wakterm on both the client and server!\n\
     The server version is {} (codec version {}),\n\
     which is not compatible with our version \n\
     {} (codec version {}).",
    version,
    codec_vers,
    config::wakterm_version(),
    CODEC_VERSION
)]
pub struct IncompatibleVersionError {
    pub version: String,
    pub codec_vers: usize,
}

fn is_likely_version_probe_decode_mismatch(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let text = cause.to_string();
        text.contains("Invalid Bool Encoding")
            || text.contains("InvalidTagEncoding")
            || text.contains("invalid value")
            || text.contains("invalid type")
            || text.contains("invalid length")
            || text.contains("missing field")
            || text.contains("unknown variant")
    })
}

fn version_probe_step_from_error(err: &anyhow::Error) -> Option<VersionProbeStep> {
    err.chain().find_map(|cause| {
        cause
            .downcast_ref::<VersionProbeTimeout>()
            .map(|timeout| timeout.step)
            .or_else(|| {
                cause
                    .downcast_ref::<VersionProbeStepMarker>()
                    .map(|marker| marker.step)
            })
            .or_else(|| match cause.to_string().as_str() {
                "Version probe step: GetCodecVersion" => Some(VersionProbeStep::GetCodecVersion),
                "Version probe step: SetClientId" => Some(VersionProbeStep::SetClientId),
                _ => None,
            })
    })
}

fn format_version_probe_error(err: &anyhow::Error) -> String {
    if let Some(timeout) = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<VersionProbeTimeout>())
    {
        timeout.step.timeout_message().to_string()
    } else if err.root_cause().is::<CorruptResponse>() {
        "Received an implausible and likely corrupt response from \
        the server. This can happen if the remote host outputs \
        to stdout prior to running commands. \
        Check your shell startup!"
            .to_string()
    } else if err.root_cause().is::<ChannelSendError>() {
        "Internal channel was closed prior to sending request. \
        This may indicate that the remote host output invalid data \
        to stdout prior to running the requested command. \
        Check your shell startup!"
            .to_string()
    } else if is_likely_version_probe_decode_mismatch(err) {
        format!(
            "Please install the same version of wakterm on both the client and server!\n\
             This client is {} (codec version {}).\n\
             {}: {err:#}\n\
             This usually means that an older or otherwise mismatched mux server \
             is still running. Restart or redeploy the mux server and try again.\n\
             It can also happen if the remote host outputs to stdout prior to \
             running commands; check your shell startup.",
            config::wakterm_version(),
            CODEC_VERSION,
            version_probe_step_from_error(err)
                .unwrap_or(VersionProbeStep::GetCodecVersion)
                .decode_mismatch_context(),
        )
    } else {
        let context = version_probe_step_from_error(err)
            .map(VersionProbeStep::generic_error_context)
            .unwrap_or("while being asked for its version");
        format!(
            "Please install the same version of wakterm on both \
             the client and server! The server reported error '{err}' \
             {context}. This likely means that the server is older \
             than the client, but it could also happen if the remote \
             host outputs to stdout prior to running commands. \
             Check your shell startup!",
        )
    }
}

macro_rules! rpc {
    ($method_name:ident, $request_type:ident, $response_type:ident) => {
        pub async fn $method_name(&self, pdu: $request_type) -> anyhow::Result<$response_type> {
            let start = std::time::Instant::now();
            let result = self.send_pdu(Pdu::$request_type(pdu)).await;
            let elapsed = start.elapsed();
            metrics::histogram!("rpc", "method" => stringify!($method_name)).record(elapsed);
            metrics::counter!("rpc.count", "method" => stringify!($method_name)).increment(1);
            match result {
                Ok(Pdu::$response_type(res)) => Ok(res),
                Ok(_) => bail!("unexpected response {:?}", result),
                Err(err) => Err(err),
            }
        }
    };

    // This variant allows omitting the request parameter; this is useful
    // in the case where the struct is empty and present only for the purpose
    // of typing the request.
    ($method_name:ident, $request_type:ident=(), $response_type:ident) => {
        #[allow(dead_code)]
        pub async fn $method_name(&self) -> anyhow::Result<$response_type> {
            let start = std::time::Instant::now();
            let result = self.send_pdu(Pdu::$request_type($request_type{})).await;
            let elapsed = start.elapsed();
            metrics::histogram!("rpc", "method" => stringify!($method_name)).record(elapsed);
            metrics::counter!("rpc.count", "method" => stringify!($method_name)).increment(1);
            match result {
                Ok(Pdu::$response_type(res)) => Ok(res),
                Ok(_) => bail!("unexpected response {:?}", result),
                Err(err) => Err(err),
            }
        }
    };
}

fn process_unilateral_inner(pane_id: PaneId, local_domain_id: DomainId, decoded: DecodedPdu) {
    promise::spawn::spawn(async move {
        process_unilateral_inner_async(pane_id, local_domain_id, decoded).await?;
        Ok::<(), anyhow::Error>(())
    })
    .detach();
}

async fn process_unilateral_inner_async(
    pane_id: PaneId,
    local_domain_id: DomainId,
    decoded: DecodedPdu,
) -> anyhow::Result<()> {
    let mux = match Mux::try_get() {
        Some(mux) => mux,
        None => {
            // This can happen for some client scenarios; it is ok to ignore it.
            return Ok(());
        }
    };

    let client_domain = mux
        .get_domain(local_domain_id)
        .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
    let client_domain = client_domain
        .downcast_ref::<ClientDomain>()
        .ok_or_else(|| anyhow!("domain {} is not a ClientDomain instance", local_domain_id))?;

    // If we get a push for a pane that we don't yet know about,
    // it means that some other client has manipulated the mux
    // topology; we need to re-sync.
    let local_pane_id = match client_domain.remote_to_local_pane_id(pane_id) {
        Some(p) => p,
        None => {
            log::debug!("got {decoded:?}, pane not found locally, resync");
            client_domain
                .resync_coalesced("output for a pane this client does not know")
                .await?;
            client_domain
                .remote_to_local_pane_id(pane_id)
                .ok_or_else(|| {
                    anyhow!("remote pane id {} does not have a local pane id", pane_id)
                })?
        }
    };

    let pane = match mux.get_pane(local_pane_id) {
        Some(p) => p,
        None => {
            log::debug!("got {decoded:?}, but local pane {local_pane_id} no longer exists; resync");
            client_domain
                .resync_coalesced("output for a pane this client removed")
                .await?;

            let local_pane_id =
                client_domain
                    .remote_to_local_pane_id(pane_id)
                    .ok_or_else(|| {
                        anyhow!("remote pane id {} does not have a local pane id", pane_id)
                    })?;

            mux.get_pane(local_pane_id)
                .ok_or_else(|| anyhow!("local pane {local_pane_id} not found"))?
        }
    };
    let client_pane = pane.downcast_ref::<ClientPane>().ok_or_else(|| {
        log::error!(
            "received unilateral PDU for pane {} which is \
                     not an instance of ClientPane: {:?}",
            local_pane_id,
            decoded.pdu
        );
        anyhow!(
            "received unilateral PDU for pane {} which is \
                     not an instance of ClientPane: {:?}",
            local_pane_id,
            decoded.pdu
        )
    })?;
    client_pane.process_unilateral(decoded.pdu).await
}

fn process_unilateral(
    local_domain_id: Option<DomainId>,
    decoded: DecodedPdu,
) -> anyhow::Result<()> {
    let local_domain_id = match local_domain_id {
        Some(id) => id,
        None => {
            // FIXME: We currently get a bunch of these; we'll need
            // to do something to advise the server when we want them.
            // For now, we just ignore them.
            log::trace!(
                "client doesn't have a real local domain, \
                 so unilateral message cannot be processed by it"
            );
            return Ok(());
        }
    };
    match &decoded.pdu {
        Pdu::WindowWorkspaceChanged(WindowWorkspaceChanged {
            window_id,
            workspace,
        }) => {
            let window_id = *window_id;
            let workspace = workspace.to_string();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                let local_window_id = client_domain
                    .remote_to_local_window_id(window_id)
                    .ok_or_else(|| anyhow!("no local window for remote window id {}", window_id))?;
                if let Some(mut window) = mux.get_window_mut(local_window_id) {
                    window.set_workspace(&workspace);
                }

                anyhow::Result::<()>::Ok(())
            })
            .detach();

            return Ok(());
        }
        Pdu::WindowTitleChanged(WindowTitleChanged { window_id, title }) => {
            let title = title.to_string();
            let window_id = *window_id;
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                client_domain.process_remote_window_title_change(window_id, title);
                anyhow::Result::<()>::Ok(())
            })
            .detach();
            return Ok(());
        }
        Pdu::RenameWorkspace(RenameWorkspace {
            old_workspace,
            new_workspace,
        }) => {
            let old_workspace = old_workspace.to_string();
            let new_workspace = new_workspace.to_string();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                log::debug!("got a rename {old_workspace} -> {new_workspace}");
                mux.rename_workspace(&old_workspace, &new_workspace);
                anyhow::Result::<()>::Ok(())
            })
            .detach();
            return Ok(());
        }
        Pdu::TabTitleChanged(TabTitleChanged {
            tab_id,
            title,
            badge,
        }) => {
            let title = title.to_string();
            let tab_id = *tab_id;
            let badge = badge.clone();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                client_domain.process_remote_tab_title_change(tab_id, title, badge);
                // Tab title changes can reflect agent icon/badge state changes
                // without a topology update. Refresh only the mirrored status
                // cache so a background update cannot alter local focus.
                client_domain.refresh_cached_remote_status().await
            })
            .detach();
            return Ok(());
        }
        Pdu::AgentMetadataChanged(AgentMetadataChanged { pane_id, metadata }) => {
            let pane_id = *pane_id;
            let metadata = metadata.clone();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                if client_domain.process_remote_agent_metadata_change(pane_id, metadata.as_ref()) {
                    Ok(())
                } else {
                    client_domain.resync_coalesced("AgentMetadataChanged").await
                }
            })
            .detach();
            return Ok(());
        }
        Pdu::TabAddedToWindow(_) => {
            log::trace!("resync due to {:?}", decoded.pdu);
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                client_domain.resync_coalesced("TabAddedToWindow").await
            })
            .detach();

            return Ok(());
        }
        Pdu::TabResized(TabResized { tab_id, size }) => {
            // A tab laid out for a new outer size is laid out the same way
            // here; any other change of its layout is read back.
            let (remote_tab_id, size) = (*tab_id, *size);
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                if let Some(size) = size {
                    if client_domain.apply_remote_tab_size(remote_tab_id, size) {
                        return Ok(());
                    }
                }
                client_domain
                    .resync_coalesced("a tab's layout changed")
                    .await
            })
            .detach();

            return Ok(());
        }
        Pdu::TabOrderChanged(TabOrderChanged { window_id, tab_ids }) => {
            let window_id = *window_id;
            let tab_ids = tab_ids.clone();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                if let Err(err) = client_domain.process_remote_tab_order(window_id, &tab_ids) {
                    log::warn!(
                        "cannot apply remote tab order for window {}: {:#}; resyncing",
                        window_id,
                        err
                    );
                    client_domain.resync_coalesced("TabOrderChanged").await?;
                }
                anyhow::Result::<()>::Ok(())
            })
            .detach();
            return Ok(());
        }
        Pdu::ParkedTabsChanged(ParkedTabsChanged {
            window_id,
            tab_ids,
            parked_tab_ids,
        }) => {
            let window_id = *window_id;
            let tab_ids = tab_ids.clone();
            let parked_tab_ids = parked_tab_ids.clone();
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::try_get().ok_or_else(|| anyhow!("no more mux"))?;
                let client_domain = mux
                    .get_domain(local_domain_id)
                    .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                let client_domain =
                    client_domain
                        .downcast_ref::<ClientDomain>()
                        .ok_or_else(|| {
                            anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                        })?;

                if let Err(err) =
                    client_domain.process_remote_parked_tabs(window_id, &tab_ids, &parked_tab_ids)
                {
                    log::warn!(
                        "cannot apply remote parked tabs for window {}: {:#}; resyncing",
                        window_id,
                        err
                    );
                    client_domain.resync_coalesced("ParkedTabsChanged").await?;
                }
                anyhow::Result::<()>::Ok(())
            })
            .detach();
            return Ok(());
        }
        _ => {}
    }

    if let Some(pane_id) = decoded.pdu.pane_id() {
        promise::spawn::spawn_into_main_thread(async move {
            process_unilateral_inner(pane_id, local_domain_id, decoded)
        })
        .detach();
    } else {
        bail!("don't know how to handle {:?}", decoded);
    }
    Ok(())
}

#[derive(Error, Debug, Clone, PartialEq, Eq)]
enum NotReconnectableError {
    #[error("Client was destroyed")]
    ClientWasDestroyed,
}

fn client_thread(
    reconnectable: &mut Reconnectable,
    local_domain_id: Option<DomainId>,
    rx: &mut Receiver<ReaderMessage>,
) -> anyhow::Result<()> {
    log::debug!(
        "client thread starting for domain {:?} reconnectable={}",
        local_domain_id,
        reconnectable.reconnectable()
    );
    block_on(client_thread_async(reconnectable, local_domain_id, rx))
}

async fn client_thread_async(
    reconnectable: &mut Reconnectable,
    local_domain_id: Option<DomainId>,
    rx: &mut Receiver<ReaderMessage>,
) -> anyhow::Result<()> {
    let mut next_serial = 1u64;

    struct Promises {
        map: HashMap<u64, Sender<anyhow::Result<Pdu>>>,
        ignored_responses: HashSet<u64>,
    }

    impl Promises {
        fn fail_all(&mut self, reason: &str) {
            log::trace!("failing all promises: {}", reason);
            for (_, promise) in self.map.drain() {
                let _ = promise.try_send(Err(anyhow!("{}", reason)));
            }
        }
    }

    impl Drop for Promises {
        fn drop(&mut self) {
            self.fail_all("Client was destroyed");
        }
    }
    let mut promises = Promises {
        map: HashMap::new(),
        ignored_responses: HashSet::new(),
    };

    let mut stream = reconnectable.take_stream().unwrap();

    async fn send_queued_pdu(
        stream: &mut Box<dyn AsyncReadAndWrite>,
        promises: &mut Promises,
        next_serial: &mut u64,
        pdu: Pdu,
        promise: Option<Sender<anyhow::Result<Pdu>>>,
    ) -> anyhow::Result<()> {
        let serial = *next_serial;
        *next_serial += 1;
        let pdu_name = pdu.pdu_name();
        log::debug!("client thread sending serial {} {}", serial, pdu_name);
        if let Some(promise) = promise {
            promises.map.insert(serial, promise);
        } else {
            promises.ignored_responses.insert(serial);
        }

        pdu.encode_async(stream, serial)
            .await
            .context("encoding a PDU to send to the server")?;
        stream.flush().await.context("flushing PDU to server")?;
        log::debug!("client thread flushed serial {} {}", serial, pdu_name);
        Ok(())
    }

    loop {
        match rx.try_recv() {
            Ok(ReaderMessage::SendPdu { pdu, promise }) => {
                send_queued_pdu(
                    &mut stream,
                    &mut promises,
                    &mut next_serial,
                    pdu,
                    Some(promise),
                )
                .await?;
                continue;
            }
            Ok(ReaderMessage::SendPduNoWait { pdu }) => {
                send_queued_pdu(&mut stream, &mut promises, &mut next_serial, pdu, None).await?;
                continue;
            }
            Ok(ReaderMessage::Readable) => {}
            Err(TryRecvError::Closed) => {
                return Err(NotReconnectableError::ClientWasDestroyed.into());
            }
            Err(TryRecvError::Empty) => {}
        }

        let rx_msg = rx.recv();
        let wait_for_read = stream
            .wait_for_readable()
            .map(|_| Ok(ReaderMessage::Readable));

        match smol::future::or(rx_msg, wait_for_read).await {
            Ok(ReaderMessage::SendPdu { pdu, promise }) => {
                send_queued_pdu(
                    &mut stream,
                    &mut promises,
                    &mut next_serial,
                    pdu,
                    Some(promise),
                )
                .await?;
            }
            Ok(ReaderMessage::SendPduNoWait { pdu }) => {
                send_queued_pdu(&mut stream, &mut promises, &mut next_serial, pdu, None).await?;
            }
            Ok(ReaderMessage::Readable) => {
                match Pdu::decode_async(&mut stream, Some(next_serial)).await {
                    Ok(decoded) => {
                        log::debug!(
                            "decoded serial {} {}",
                            decoded.serial,
                            decoded.pdu.pdu_name()
                        );
                        if decoded.serial == 0 {
                            process_unilateral(local_domain_id, decoded)
                                .context("processing unilateral PDU from server")
                                .map_err(|e| {
                                    log::error!("process_unilateral: {:?}", e);
                                    e
                                })?;
                        } else if let Some(promise) = promises.map.remove(&decoded.serial) {
                            log::debug!(
                                "client thread delivering serial {} {} to waiter",
                                decoded.serial,
                                decoded.pdu.pdu_name()
                            );
                            if promise.try_send(Ok(decoded.pdu)).is_err() {
                                return Err(NotReconnectableError::ClientWasDestroyed.into());
                            }
                        } else if promises.ignored_responses.remove(&decoded.serial) {
                            log::debug!(
                                "client thread dropped no-wait response serial {} {}",
                                decoded.serial,
                                decoded.pdu.pdu_name()
                            );
                        } else {
                            let reason =
                                format!("got serial {:?} without a corresponding promise", decoded);
                            promises.fail_all(&reason);
                            anyhow::bail!("{}", reason);
                        }
                    }
                    Err(err) => {
                        let reason = format!("Error while decoding response pdu: {:#}", err);
                        log::error!("{}", reason);
                        promises.fail_all(&reason);
                        return Err(err).context("Error while decoding response pdu");
                    }
                }
            }
            Err(_) => {
                return Err(NotReconnectableError::ClientWasDestroyed.into());
            }
        }
    }
}

pub fn unix_connect_with_retry(
    target: &UnixTarget,
    just_spawned: bool,
    max_attempts: Option<u64>,
) -> anyhow::Result<UnixStream> {
    let mut error = None;

    if just_spawned {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let max_attempts = max_attempts.unwrap_or(10);

    for iter in 0..max_attempts {
        if iter > 0 {
            std::thread::sleep(std::time::Duration::from_millis(iter * 50));
        }
        match target {
            UnixTarget::Socket(path) => match UnixStream::connect(path) {
                Ok(stream) => return Ok(stream),
                Err(err) => {
                    error =
                        Some(Err(err).with_context(|| format!("connecting to {}", path.display())))
                }
            },
            UnixTarget::Proxy(argv) => {
                let mut cmd = std::process::Command::new(&argv[0]);
                cmd.args(&argv[1..]);

                let (a, b) = filedescriptor::socketpair()?;

                cmd.stdin(b.as_stdio()?);
                cmd.stdout(b.as_stdio()?);
                cmd.stderr(std::process::Stdio::inherit());
                let mut child = cmd
                    .spawn()
                    .with_context(|| format!("spawning proxy command {:?}", cmd))?;

                error.take();

                // Grace period to detect whether connection failed
                for _ in 0..5 {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    match child.try_wait() {
                        Ok(Some(status)) => {
                            error = Some(Err(anyhow!(
                                "{:?} exited already with status {:?}",
                                cmd,
                                status
                            )));
                            continue;
                        }
                        Ok(None) => {
                            error.take();
                        }
                        Err(err) => {
                            error =
                                Some(Err(err).context(format!("spawning proxy command {:?}", cmd)));
                            continue;
                        }
                    }
                }

                if error.is_none() {
                    #[cfg(unix)]
                    unsafe {
                        use std::os::unix::io::{FromRawFd, IntoRawFd};
                        return Ok(UnixStream::from_raw_fd(a.into_raw_fd()));
                    }
                    #[cfg(windows)]
                    unsafe {
                        use std::os::windows::io::{FromRawSocket, IntoRawSocket};
                        return Ok(UnixStream::from_raw_socket(a.into_raw_socket()));
                    }
                }
            }
        }
    }

    error.expect("only get here after at least one unix fail")
}

#[async_trait(?Send)]
pub trait AsyncReadAndWrite: Unpin + AsyncRead + AsyncWrite + std::fmt::Debug + Send {
    async fn wait_for_readable(&self) -> anyhow::Result<()>;
}

#[async_trait(?Send)]
impl<T> AsyncReadAndWrite for Async<T>
where
    T: std::fmt::Debug,
    T: std::io::Write,
    T: std::io::Read,
    T: Send,
    T: async_io::IoSafe,
{
    async fn wait_for_readable(&self) -> anyhow::Result<()> {
        Ok(self.readable().await?)
    }
}

#[derive(Debug)]
struct Reconnectable {
    config: ClientDomainConfig,
    stream: Option<Box<dyn AsyncReadAndWrite>>,
    tls_creds: Option<GetTlsCredsResponse>,
}

struct SshStream {
    stdin: FileDescriptor,
    stdout: FileDescriptor,
}

unsafe impl async_io::IoSafe for SshStream {}

impl std::fmt::Debug for SshStream {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::result::Result<(), std::fmt::Error> {
        write!(fmt, "SshStream {{...}}")
    }
}

#[cfg(unix)]
impl AsFd for SshStream {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.stdout.as_fd()
    }
}

#[cfg(unix)]
impl AsRawFd for SshStream {
    fn as_raw_fd(&self) -> RawFd {
        self.stdout.as_raw_fd()
    }
}

#[cfg(windows)]
impl AsRawSocket for SshStream {
    fn as_raw_socket(&self) -> RawSocket {
        self.stdout.as_raw_socket()
    }
}

#[cfg(windows)]
impl AsSocket for SshStream {
    fn as_socket(&self) -> BorrowedSocket<'_> {
        self.stdout.as_socket()
    }
}

impl Read for SshStream {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, std::io::Error> {
        self.stdout.read(buf)
    }
}

impl Write for SshStream {
    fn write(&mut self, buf: &[u8]) -> Result<usize, std::io::Error> {
        self.stdin.write(buf)
    }
    fn flush(&mut self) -> Result<(), std::io::Error> {
        self.stdin.flush()
    }
}

impl Reconnectable {
    fn new(config: ClientDomainConfig, stream: Option<Box<dyn AsyncReadAndWrite>>) -> Self {
        Self {
            config,
            stream,
            tls_creds: None,
        }
    }

    fn tls_creds_path(&self) -> anyhow::Result<PathBuf> {
        let path = config::pki_dir()?.join(self.config.name());
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }

    fn tls_creds_ca_path(&self) -> anyhow::Result<PathBuf> {
        Ok(self.tls_creds_path()?.join("ca.pem"))
    }

    fn tls_creds_cert_path(&self) -> anyhow::Result<PathBuf> {
        Ok(self.tls_creds_path()?.join("cert.pem"))
    }

    fn take_stream(&mut self) -> Option<Box<dyn AsyncReadAndWrite>> {
        self.stream.take()
    }

    fn is_local(&mut self) -> bool {
        matches!(&self.config, ClientDomainConfig::Unix(_))
    }

    fn reconnectable(&mut self) -> bool {
        match &self.config {
            // It doesn't make sense to reconnect to a unix socket; we only
            // get disconnected it it dies, so respawning it would not preserve
            // the set of tabs and we'd have confusing and inconsistent state
            ClientDomainConfig::Unix(_) => false,
            ClientDomainConfig::Tls(_) => true,
            // It *does* make sense to reconnect with an ssh session, but we
            // need to grow some smarts about whether the disconnect was because
            // we sent CTRL-D to close the last session, or whether it was a network
            // level disconnect, because we will otherwise throw up authentication
            // dialogs that would be annoying
            ClientDomainConfig::Ssh(_) => false,
        }
    }

    fn connect(
        &mut self,
        initial: bool,
        ui: &mut ConnectionUI,
        no_auto_start: bool,
    ) -> anyhow::Result<()> {
        match self.config.clone() {
            ClientDomainConfig::Unix(unix_dom) => {
                self.unix_connect(unix_dom, initial, ui, no_auto_start)
            }
            ClientDomainConfig::Tls(tls) => self.tls_connect(tls, initial, ui),
            ClientDomainConfig::Ssh(ssh) => self.ssh_connect(ssh, initial, ui),
        }
    }

    /// Resolve the path to wakterm for the remote system.
    /// We can't simply derive this from the current executable because
    /// we are being asked to produce a path for the remote system and
    /// we don't really know anything about it.
    /// `path` comes from the SshDoman::remote_wakterm_path option; if set
    /// then the user has told us where to look.
    /// Otherwise, we have to rely on the `PATH` environment for the remote
    /// system, and we don't know if it is even running unix, or whether
    /// any given shell syntax will help us provide a more meaningful
    /// message to the user.
    fn wakterm_bin_path(path: &Option<String>) -> String {
        path.as_deref().unwrap_or("wakterm").to_string()
    }

    fn ssh_connect(
        &mut self,
        ssh_dom: SshDomain,
        initial: bool,
        ui: &mut ConnectionUI,
    ) -> anyhow::Result<()> {
        let ssh_config = mux::ssh::ssh_domain_to_ssh_config(&ssh_dom)?;

        let sess = ssh_connect_with_ui(ssh_config, ui)?;
        let proxy_bin = Self::wakterm_bin_path(&ssh_dom.remote_wakterm_path);

        let cmd = if let Some(cmd) = ssh_dom.override_proxy_command.clone() {
            cmd
        } else if initial {
            format!("{} cli --prefer-mux proxy", proxy_bin)
        } else {
            format!("{} cli --prefer-mux --no-auto-start proxy", proxy_bin)
        };
        ui.output_str(&format!("Running: {}\n", cmd));
        log::debug!("going to run {}", cmd);

        let exec = smol::block_on(async {
            sess.exec_without_agent_forwarding(&cmd, None)
                .or(async {
                    smol::Timer::after(Duration::from_secs(20)).await;
                    Err(anyhow!(
                        "timed out waiting for remote proxy command to start: {}",
                        cmd
                    ))
                })
                .await
        })?;

        let mut stderr = exec.stderr;
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while let Ok(len) = stderr.read(&mut buf) {
                if len == 0 {
                    break;
                } else {
                    let stderr = &buf[0..len];
                    log::error!("ssh stderr: {}", String::from_utf8_lossy(stderr));
                }
            }
        });

        // This is a bit gross, but it helps to surface errors in running
        // the proxy, and prevents us from hanging forever after the process
        // has died
        let mut child = exec.child;
        std::thread::spawn(move || match child.wait() {
            Err(err) => log::error!("waiting on {} failed: {:#}", cmd, err),
            Ok(status) if !status.success() => log::error!("{}: {}", cmd, status),
            _ => {}
        });

        log::debug!("ssh proxy exec returned; constructing Async SshStream");
        let stream: Box<dyn AsyncReadAndWrite> = Box::new(Async::new(SshStream {
            stdin: exec.stdin,
            stdout: exec.stdout,
        })?);
        log::debug!("ssh Async SshStream constructed; storing stream");
        self.stream.replace(stream);
        log::debug!("ssh_connect completed");
        Ok(())
    }

    fn unix_connect(
        &mut self,
        unix_dom: UnixDomain,
        initial: bool,
        ui: &mut ConnectionUI,
        no_auto_start: bool,
    ) -> anyhow::Result<()> {
        let target = unix_dom.target();
        ui.output_str(&format!("Connect to {:?}\n", target));
        log::trace!("connect to {:?}", target);

        let max_attempts = if no_auto_start { Some(1) } else { None };

        let stream = match unix_connect_with_retry(&target, false, max_attempts) {
            Ok(stream) => stream,
            Err(e) => {
                if no_auto_start || unix_dom.no_serve_automatically || !initial {
                    bail!("failed to connect to {:?}: {}", target, e);
                }
                log::warn!(
                    "While connecting to {:?}: {}.  Will try spawning the server.",
                    target,
                    e
                );
                ui.output_str(&format!("Error: {}.  Will try spawning server.\n", e));

                let argv = unix_dom.serve_command()?;

                let mut cmd = std::process::Command::new(&argv[0]);
                cmd.args(&argv[1..]);

                #[cfg(unix)]
                if let Some(mask) = umask::UmaskSaver::saved_umask() {
                    unsafe {
                        cmd.pre_exec(move || {
                            libc::umask(mask);
                            Ok(())
                        });
                    }
                }

                log::warn!("Running: {:?}", cmd);
                ui.output_str(&format!("Running: {:?}\n", cmd));

                let child = cmd
                    .spawn()
                    .with_context(|| format!("while spawning {:?}", cmd))?;
                std::thread::spawn(move || match child.wait_with_output() {
                    Ok(out) => {
                        if let Ok(stdout) = std::str::from_utf8(&out.stdout) {
                            if !stdout.is_empty() {
                                log::warn!("stdout: {}", stdout);
                            }
                        }
                        if let Ok(stderr) = std::str::from_utf8(&out.stderr) {
                            if !stderr.is_empty() {
                                log::warn!("stderr: {}", stderr);
                            }
                        }
                    }
                    Err(err) => {
                        log::error!("spawn: {:#}", err);
                    }
                });

                unix_connect_with_retry(&target, true, None).with_context(|| {
                    format!("(after spawning server) failed to connect to {:?}", target)
                })?
            }
        };

        ui.output_str("Connected!\n");
        stream.set_read_timeout(Some(unix_dom.read_timeout))?;
        stream.set_write_timeout(Some(unix_dom.write_timeout))?;
        let stream: Box<dyn AsyncReadAndWrite> = Box::new(Async::new(stream)?);
        self.stream.replace(stream);
        Ok(())
    }

    pub fn tls_connect(
        &mut self,
        tls_client: TlsDomainClient,
        _initial: bool,
        ui: &mut ConnectionUI,
    ) -> anyhow::Result<()> {
        openssl::init();

        let remote_address = &tls_client.remote_address;

        let remote_host_name = remote_address.split(':').next().ok_or_else(|| {
            anyhow!(
                "expected mux_server_remote_address to have the form 'host:port', but have {}",
                remote_address
            )
        })?;

        // If we are reconnecting and already bootstrapped via SSH, let's see if
        // we can connect using those same credentials and avoid running through
        // the SSH authentication flow.
        if let Some(Ok(_)) = tls_client.ssh_parameters() {
            match self.try_connect(&tls_client, ui, &remote_address, remote_host_name) {
                Ok(stream) => {
                    self.stream.replace(stream);
                    return Ok(());
                }
                Err(err) => {
                    if let Some(ioerr) = err.root_cause().downcast_ref::<std::io::Error>() {
                        match ioerr.kind() {
                            std::io::ErrorKind::ConnectionRefused => {
                                // Server isn't up yet; let's proceed with bootstrap
                            }
                            _ => {
                                // If it is an IO error that implies that we had an issue
                                // reaching or otherwise talking to the remote host.
                                // Re-attempting the SSH bootstrap most likely will not
                                // succeed so we let this bubble up.
                                return Err(err);
                            }
                        }
                    }
                    ui.output_str(&format!(
                        "Failed to reuse creds: {:?}\nWill retry bootstrap via SSH\n",
                        err
                    ));
                }
            }
        }

        if let Some(Ok(ssh_params)) = tls_client.ssh_parameters() {
            if self.tls_creds.is_none() {
                // We need to bootstrap via an ssh session

                let mut ssh_config = wakterm_ssh::Config::new();
                ssh_config.add_default_config_files();

                let mut fields = ssh_params.host_and_port.split(':');
                let host = fields
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("no host component somehow"))?;
                let port = fields.next();

                let mut ssh_config = ssh_config.for_host(host);
                if let Some(username) = &ssh_params.username {
                    ssh_config.insert("user".to_string(), username.to_string());
                }
                if let Some(port) = port {
                    ssh_config.insert("port".to_string(), port.to_string());
                }

                let sess = ssh_connect_with_ui(ssh_config, ui)?;

                let creds = ui.run_and_log_error(|| {
                    // The `tlscreds` command will start the server if needed and then
                    // obtain client credentials that we can use for tls.
                    let cmd = format!(
                        "{} cli tlscreds",
                        Self::wakterm_bin_path(&tls_client.remote_wakterm_path)
                    );

                    ui.output_str(&format!("Running: {}\n", cmd));
                    let mut exec = smol::block_on(async {
                        sess.exec_without_agent_forwarding(&cmd, None)
                            .or(async {
                                smol::Timer::after(Duration::from_secs(20)).await;
                                Err(anyhow!(
                                    "timed out waiting for remote tls bootstrap command to start: {}",
                                    cmd
                                ))
                            })
                            .await
                    })
                    .with_context(|| format!("executing `{}` on remote host", cmd))?;

                    log::debug!("waiting for command to finish");
                    let status = exec.child.wait()?;
                    if !status.success() {
                        anyhow::bail!("{} failed", cmd);
                    }

                    drop(exec.stdin);

                    let mut stderr = exec.stderr;
                    thread::spawn(move || {
                        // stderr is ideally empty
                        let mut err = String::new();
                        let _ = stderr.read_to_string(&mut err);
                        if !err.is_empty() {
                            log::error!("remote: `{}` stderr -> `{}`", cmd, err);
                        }
                    });

                    let creds = match Pdu::decode(exec.stdout)
                        .context("reading tlscreds response")?
                        .pdu
                    {
                        Pdu::GetTlsCredsResponse(creds) => creds,
                        _ => bail!("unexpected response to tlscreds"),
                    };

                    // Save the credentials to disk, as that is currently the easiest
                    // way to get them into openssl.  Ideally we'd keep these entirely
                    // in memory.
                    std::fs::write(&self.tls_creds_ca_path()?, creds.ca_cert_pem.as_bytes())?;
                    std::fs::write(
                        &self.tls_creds_cert_path()?,
                        creds.client_cert_pem.as_bytes(),
                    )?;
                    log::info!("got TLS creds");
                    Ok(creds)
                })?;
                self.tls_creds.replace(creds);
            }
        }

        let cloned_ui = ui.clone();
        let stream = cloned_ui.run_and_log_error({
            || self.try_connect(&tls_client, ui, &remote_address, remote_host_name)
        })?;
        self.stream.replace(stream);
        Ok(())
    }

    fn try_connect(
        &mut self,
        tls_client: &TlsDomainClient,
        ui: &mut ConnectionUI,
        remote_address: &str,
        remote_host_name: &str,
    ) -> anyhow::Result<Box<dyn AsyncReadAndWrite>> {
        let mut connector = SslConnector::builder(SslMethod::tls())?;

        let cert_file = match tls_client.pem_cert.clone() {
            Some(cert) => cert,
            None => self.tls_creds_cert_path()?,
        };

        connector
            .set_certificate_file(&cert_file, SslFiletype::PEM)
            .context(format!(
                "set_certificate_file to {} for TLS client",
                cert_file.display()
            ))?;

        if let Some(chain_file) = tls_client.pem_ca.as_ref() {
            connector
                .set_certificate_chain_file(&chain_file)
                .context(format!(
                    "set_certificate_chain_file to {} for TLS client",
                    chain_file.display()
                ))?;
        }

        let key_file = match tls_client.pem_private_key.clone() {
            Some(key) => key,
            None => self.tls_creds_cert_path()?,
        };
        connector
            .set_private_key_file(&key_file, SslFiletype::PEM)
            .context(format!(
                "set_private_key_file to {} for TLS client",
                key_file.display()
            ))?;

        fn load_cert(name: &Path) -> anyhow::Result<X509> {
            let cert_bytes = std::fs::read(name)?;
            log::trace!("loaded {}", name.display());
            Ok(X509::from_pem(&cert_bytes)?)
        }
        for name in &tls_client.pem_root_certs {
            if name.is_dir() {
                for entry in std::fs::read_dir(name)? {
                    if let Ok(cert) = load_cert(&entry?.path()) {
                        connector.cert_store_mut().add_cert(cert).ok();
                    }
                }
            } else {
                connector.cert_store_mut().add_cert(load_cert(name)?)?;
            }
        }

        if let Ok(ca_path) = self.tls_creds_ca_path() {
            if ca_path.exists() {
                connector.cert_store_mut().add_cert(load_cert(&ca_path)?)?;
            }
        }

        let connector = connector.build();
        let connector = connector
            .configure()?
            .verify_hostname(!tls_client.accept_invalid_hostnames);

        ui.output_str(&format!("Connecting to {} using TLS\n", remote_address));
        let stream = TcpStream::connect(remote_address)
            .with_context(|| format!("connecting to {}", remote_address))?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(tls_client.write_timeout))?;
        stream.set_read_timeout(Some(tls_client.read_timeout))?;

        let stream = Box::new(Async::new(AsyncSslStream::new(
            connector
                .connect(
                    tls_client
                        .expected_cn
                        .as_deref()
                        .unwrap_or(remote_host_name),
                    stream,
                )
                .with_context(|| {
                    format!(
                        "SslConnector for {} with host name {}",
                        remote_address, remote_host_name,
                    )
                })?,
        ))?);
        ui.output_str("TLS Connected!\n");
        Ok(stream)
    }
}

impl Client {
    async fn await_version_probe_step<T, F>(
        &self,
        step: VersionProbeStep,
        ui: &ConnectionUI,
        fut: F,
    ) -> anyhow::Result<T>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        if let Some(message) = step.progress_message() {
            ui.output_str(message);
        }

        fut.or(async move {
            smol::Timer::after(Duration::from_secs(60)).await;
            Err(VersionProbeTimeout { step }.into())
        })
        .await
        .context(VersionProbeStepMarker { step })
    }

    fn new(local_domain_id: Option<DomainId>, mut reconnectable: Reconnectable) -> Self {
        log::debug!(
            "Client::new starting for domain {:?} config={}",
            local_domain_id,
            reconnectable.config.name()
        );
        let client_domain_config = reconnectable.config.clone();
        let is_reconnectable = reconnectable.reconnectable();
        let is_local = reconnectable.is_local();
        let (sender, mut receiver) = unbounded();
        let client_id = ClientId::new();
        let view_id = ClientViewId::persistent();

        thread::spawn(move || {
            const BASE_INTERVAL: Duration = Duration::from_secs(1);
            const MAX_INTERVAL: Duration = Duration::from_secs(10);

            let mut backoff = BASE_INTERVAL;
            loop {
                if let Err(e) = client_thread(&mut reconnectable, local_domain_id, &mut receiver) {
                    if !reconnectable.reconnectable() || local_domain_id.is_none() {
                        log::debug!("client thread ended: {}", e);
                        break;
                    }

                    let local_domain_id = local_domain_id.expect("checked above");

                    if let Some(ioerr) = e.root_cause().downcast_ref::<std::io::Error>() {
                        if let std::io::ErrorKind::UnexpectedEof = ioerr.kind() {
                            // Don't reconnect for a simple EOF
                            log::error!("server closed connection ({})", e);
                            break;
                        }
                    }

                    if let Some(err) = e.root_cause().downcast_ref::<NotReconnectableError>() {
                        log::error!("{}; won't try to reconnect", err);
                        break;
                    }

                    let mut ui = ConnectionUI::new();
                    ui.title("wakterm: Reconnecting...");

                    loop {
                        ui.sleep_with_reason(
                            &format!("client disconnected {}; will reconnect", e),
                            backoff,
                        )
                        .ok();
                        let initial = false;
                        let no_auto_start = true; // Don't auto-start on a reconnect
                        match reconnectable.connect(initial, &mut ui, no_auto_start) {
                            Ok(_) => {
                                backoff = BASE_INTERVAL;
                                log::error!("Reconnected!");
                                promise::spawn::spawn_into_main_thread(async move {
                                    ClientDomain::reattach(local_domain_id, ui).await.ok();
                                })
                                .detach();
                                break;
                            }
                            Err(err) => {
                                backoff = (backoff + backoff).min(MAX_INTERVAL);
                                ui.output_str(&format!(
                                    "problem reconnecting: {}; will reconnect in {:?}\n",
                                    err, backoff
                                ));
                            }
                        }
                    }
                } else {
                    log::error!("client_thread returned without any error condition");
                    break;
                }
            }

            async fn detach(local_domain_id: DomainId) -> anyhow::Result<()> {
                if let Some(mux) = Mux::try_get() {
                    let client_domain = mux
                        .get_domain(local_domain_id)
                        .ok_or_else(|| anyhow!("no such domain {}", local_domain_id))?;
                    let client_domain =
                        client_domain
                            .downcast_ref::<ClientDomain>()
                            .ok_or_else(|| {
                                anyhow!("domain {} is not a ClientDomain instance", local_domain_id)
                            })?;
                    client_domain.perform_detach();
                }
                Ok(())
            }
            if let Some(domain_id) = local_domain_id {
                promise::spawn::spawn_into_main_thread(async move {
                    detach(domain_id).await.ok();
                })
                .detach();
            }
        });

        log::debug!(
            "Client::new returning for domain {:?} reconnectable={} local={}",
            local_domain_id,
            is_reconnectable,
            is_local
        );

        Self {
            sender,
            local_domain_id,
            is_reconnectable,
            is_local,
            client_id,
            view_id,
            client_domain_config,
        }
    }

    pub fn into_client_domain_config(self) -> ClientDomainConfig {
        self.client_domain_config
    }

    pub async fn verify_version_compat(
        &self,
        ui: &ConnectionUI,
    ) -> anyhow::Result<GetCodecVersionResponse> {
        log::debug!(
            "verify_version_compat starting for client {:?} view {:?}",
            self.client_id,
            self.view_id
        );
        match self
            .await_version_probe_step(
                VersionProbeStep::GetCodecVersion,
                ui,
                self.get_codec_version(GetCodecVersion {}),
            )
            .await
        {
            Ok(info) if info.codec_vers == CODEC_VERSION => {
                log::debug!(
                    "verify_version_compat got codec version {} from {}",
                    info.codec_vers,
                    info.version_string
                );
                log::trace!(
                    "Server version is {} (codec version {})",
                    info.version_string,
                    info.codec_vers
                );
                ui.output_str(&format!(
                    "Server version OK: server {} (codec {}), client {} (codec {}). \
                     Registering client...\n",
                    info.version_string,
                    info.codec_vers,
                    config::wakterm_version(),
                    CODEC_VERSION,
                ));
                self.await_version_probe_step(
                    VersionProbeStep::SetClientId,
                    ui,
                    self.set_client_id(SetClientId {
                        client_id: self.client_id.clone(),
                        view_id: self.view_id.clone(),
                        is_proxy: false,
                        client_version_string: Some(config::wakterm_version().to_owned()),
                        // A client that mirrors into a local domain draws
                        // the tabs it mirrors; the CLI mirrors nothing.
                        shows_tabs: self.local_domain_id.is_some(),
                    }),
                )
                .await?;
                Ok(info)
            }
            Ok(info) => {
                let err = IncompatibleVersionError {
                    version: info.version_string,
                    codec_vers: info.codec_vers,
                };
                ui.output_str(&err.to_string());
                log::error!("{:?}", err);
                return Err(err.into());
            }
            Err(err) => {
                log::trace!("{:?}", err);
                let msg = format_version_probe_error(&err);
                ui.output_str(&msg);
                bail!("{}", msg);
            }
        }
    }

    #[allow(dead_code)]
    pub fn local_domain_id(&self) -> Option<DomainId> {
        self.local_domain_id
    }

    fn compute_unix_domain(
        prefer_mux: bool,
        class_name: &str,
    ) -> anyhow::Result<config::UnixDomain> {
        match std::env::var_os("WAKTERM_UNIX_SOCKET") {
            Some(path) if !path.is_empty() => Ok(config::UnixDomain {
                socket_path: Some(path.into()),
                ..Default::default()
            }),
            Some(_) | None => {
                if !prefer_mux {
                    if let Ok(gui) = crate::discovery::resolve_gui_sock_path(class_name) {
                        return Ok(config::UnixDomain {
                            socket_path: Some(gui),
                            no_serve_automatically: true,
                            ..Default::default()
                        });
                    }
                }

                let config = configuration();
                Ok(config
                    .unix_domains
                    .first()
                    .ok_or_else(|| {
                        anyhow!(
                            "no default unix domain is configured and WAKTERM_UNIX_SOCKET \
                             is not set in the environment"
                        )
                    })?
                    .clone())
            }
        }
    }

    pub fn new_default_unix_domain(
        initial: bool,
        ui: &mut ConnectionUI,
        no_auto_start: bool,
        prefer_mux: bool,
        class_name: &str,
    ) -> anyhow::Result<Self> {
        let unix_dom = Self::compute_unix_domain(prefer_mux, class_name)?;
        Self::new_unix_domain(None, &unix_dom, initial, ui, no_auto_start)
    }

    pub fn new_unix_domain(
        local_domain_id: Option<DomainId>,
        unix_dom: &UnixDomain,
        initial: bool,
        ui: &mut ConnectionUI,
        no_auto_start: bool,
    ) -> anyhow::Result<Self> {
        let mut reconnectable =
            Reconnectable::new(ClientDomainConfig::Unix(unix_dom.clone()), None);
        reconnectable.connect(initial, ui, no_auto_start)?;
        Ok(Self::new(local_domain_id, reconnectable))
    }

    pub fn new_tls(
        local_domain_id: DomainId,
        tls_client: &TlsDomainClient,
        ui: &mut ConnectionUI,
    ) -> anyhow::Result<Self> {
        let mut reconnectable =
            Reconnectable::new(ClientDomainConfig::Tls(tls_client.clone()), None);
        let no_auto_start = true;
        reconnectable.connect(true, ui, no_auto_start)?;
        Ok(Self::new(Some(local_domain_id), reconnectable))
    }

    pub fn new_ssh(
        local_domain_id: DomainId,
        ssh_dom: &SshDomain,
        ui: &mut ConnectionUI,
    ) -> anyhow::Result<Self> {
        log::debug!(
            "Client::new_ssh starting for domain {} host {}",
            local_domain_id,
            ssh_dom.remote_address
        );
        let mut reconnectable = Reconnectable::new(ClientDomainConfig::Ssh(ssh_dom.clone()), None);
        let no_auto_start = true;
        reconnectable.connect(true, ui, no_auto_start)?;
        log::debug!(
            "Client::new_ssh transport connected for domain {}; constructing client",
            local_domain_id
        );
        let client = Self::new(Some(local_domain_id), reconnectable);
        log::debug!("Client::new_ssh returning for domain {}", local_domain_id);
        Ok(client)
    }

    pub async fn send_pdu(&self, pdu: Pdu) -> anyhow::Result<Pdu> {
        let pdu_name = pdu.pdu_name();
        let (promise, rx) = bounded(1);
        self.sender
            .send(ReaderMessage::SendPdu { pdu, promise })
            .await
            .map_err(|_| ChannelSendError)
            .context("send_pdu send")?;
        log::debug!(
            "send_pdu waiting for response {} on client {:?} view {:?}",
            pdu_name,
            self.client_id,
            self.view_id
        );
        let result = rx.recv().await.context("send_pdu recv")?;
        log::debug!(
            "send_pdu received response {} on client {:?} view {:?}",
            pdu_name,
            self.client_id,
            self.view_id
        );
        result
    }

    pub fn send_pdu_no_wait(&self, pdu: Pdu) -> anyhow::Result<()> {
        let pdu_name = pdu.pdu_name();
        self.sender
            .try_send(ReaderMessage::SendPduNoWait { pdu })
            .map_err(|_| ChannelSendError)
            .context("send_pdu_no_wait send")?;
        log::debug!(
            "send_pdu_no_wait queued {} on client {:?} view {:?}",
            pdu_name,
            self.client_id,
            self.view_id
        );
        Ok(())
    }

    pub async fn resolve_pane_id(&self, pane_id: Option<PaneId>) -> anyhow::Result<PaneId> {
        let pane_id: PaneId = match pane_id {
            Some(p) => p,
            None => {
                if let Ok(pane) = std::env::var("WAKTERM_PANE") {
                    pane.parse()?
                } else {
                    let mut clients = self.list_clients().await?.clients;
                    clients.retain(|client| client.focused_pane_id.is_some());
                    clients.sort_by(|a, b| b.last_input.cmp(&a.last_input));
                    if clients.is_empty() {
                        anyhow::bail!(
                            "--pane-id was not specified and $WAKTERM_PANE
                         is not set in the environment, and I couldn't
                         determine which pane was currently focused"
                        );
                    }

                    clients[0]
                        .focused_pane_id
                        .expect("to have filtered out above")
                }
            }
        };
        Ok(pane_id)
    }

    rpc!(ping, Ping = (), Pong);
    rpc!(list_panes, ListPanes = (), ListPanesResponse);
    rpc!(get_pane_status, GetPaneStatus = (), GetPaneStatusResponse);
    rpc!(list_agents, ListAgents = (), ListAgentsResponse);
    rpc!(
        prepare_codex_launch,
        PrepareCodexLaunch,
        PreparedCodexLaunch
    );
    rpc!(
        list_agents_cached,
        ListAgentsCached = (),
        ListAgentsCachedResponse
    );
    rpc!(
        submit_agent_request,
        SubmitAgentRequest,
        SubmitAgentRequestResponse
    );
    rpc!(get_agent_request, GetAgentRequest, GetAgentRequestResponse);
    rpc!(
        list_agent_request_events,
        ListAgentRequestEvents,
        ListAgentRequestEventsResponse
    );
    rpc!(
        cancel_agent_request,
        CancelAgentRequest,
        CancelAgentRequestResponse
    );
    rpc!(read_agent_output, ReadAgentOutput, ReadAgentOutputResponse);
    rpc!(read_agent_events, ReadAgentEvents, ReadAgentEventsResponse);
    rpc!(
        get_agent_api_capabilities,
        GetAgentApiCapabilities,
        GetAgentApiCapabilitiesResponse
    );
    rpc!(
        list_agent_api_catalog,
        ListAgentApiCatalog,
        ListAgentApiCatalogResponse
    );
    rpc!(
        admit_agent_prompt,
        AdmitAgentPrompt,
        AdmitAgentPromptResponse
    );
    rpc!(spawn_v2, SpawnV2, SpawnResponse);
    rpc!(split_pane, SplitPane, SpawnResponse);
    rpc!(
        move_pane_to_new_tab,
        MovePaneToNewTab,
        MovePaneToNewTabResponse
    );
    rpc!(write_to_pane, WriteToPane, UnitResponse);
    rpc!(
        submit_typed_input,
        SubmitTypedInput,
        SubmitTypedInputResponse
    );
    rpc!(
        prepare_agent_input_box,
        PrepareAgentInputBox,
        PrepareAgentInputBoxResponse
    );
    rpc!(send_queued_now, SendQueuedNow, SendQueuedNowResponse);
    rpc!(
        create_agent_reminder,
        CreateAgentReminder,
        AgentReminderResponse
    );
    rpc!(
        list_agent_reminders,
        ListAgentReminders,
        ListAgentRemindersResponse
    );
    rpc!(
        cancel_agent_reminder,
        CancelAgentReminder,
        CancelAgentReminderResponse
    );
    rpc!(send_paste, SendPaste, UnitResponse);
    rpc!(key_down, SendKeyDown, UnitResponse);
    rpc!(mouse_event, SendMouseEvent, UnitResponse);
    rpc!(resize, Resize, UnitResponse);
    rpc!(resize_tab, ResizeTab, UnitResponse);
    rpc!(set_window_size, SetWindowSize, UnitResponse);
    rpc!(set_tab_order, SetTabOrder, UnitResponse);
    rpc!(set_parked_tabs, SetParkedTabs, UnitResponse);
    rpc!(rotate_panes, RotatePanes, UnitResponse);
    rpc!(set_zoomed, SetPaneZoomed, UnitResponse);
    rpc!(activate_pane_direction, ActivatePaneDirection, UnitResponse);
    rpc!(
        get_pane_render_changes,
        GetPaneRenderChanges,
        LivenessResponse
    );
    rpc!(get_lines, GetLines, GetLinesResponse);
    rpc!(
        get_dimensions,
        GetPaneRenderableDimensions,
        GetPaneRenderableDimensionsResponse
    );
    rpc!(get_codec_version, GetCodecVersion, GetCodecVersionResponse);
    rpc!(get_tls_creds, GetTlsCreds = (), GetTlsCredsResponse);
    rpc!(
        search_scrollback,
        SearchScrollbackRequest,
        SearchScrollbackResponse
    );
    rpc!(kill_pane, KillPane, UnitResponse);
    rpc!(set_client_id, SetClientId, UnitResponse);
    rpc!(list_clients, GetClientList = (), GetClientListResponse);
    rpc!(set_window_workspace, SetWindowWorkspace, UnitResponse);
    rpc!(set_client_active_tab, SetClientActiveTab, UnitResponse);
    rpc!(set_focused_pane_id, SetFocusedPane, UnitResponse);
    rpc!(
        acknowledge_agent_attention,
        AcknowledgeAgentAttention,
        UnitResponse
    );
    rpc!(set_agent_metadata, SetAgentMetadata, UnitResponse);
    rpc!(clear_agent_metadata, ClearAgentMetadata, UnitResponse);
    rpc!(
        promote_codex_app_server,
        PromoteCodexAppServer,
        UnitResponse
    );
    rpc!(
        resolve_agent_approval,
        ResolveAgentApproval,
        ResolveAgentApprovalResponse
    );
    rpc!(get_image_cell, GetImageCell, GetImageCellResponse);
    rpc!(set_configured_palette_for_pane, SetPalette, UnitResponse);
    rpc!(set_tab_title, TabTitleChanged, UnitResponse);
    rpc!(set_window_title, WindowTitleChanged, UnitResponse);
    rpc!(rename_workspace, RenameWorkspace, UnitResponse);
    rpc!(erase_scrollback, EraseScrollbackRequest, UnitResponse);
    rpc!(
        get_pane_direction,
        GetPaneDirection,
        GetPaneDirectionResponse
    );
    rpc!(adjust_pane_size, AdjustPaneSize, UnitResponse);
}

#[cfg(test)]
impl Client {
    pub(crate) fn new_for_test(
        local_domain_id: DomainId,
        client_id: ClientId,
        view_id: ClientViewId,
    ) -> Self {
        Self::new_for_test_with_requests(local_domain_id, client_id, view_id).0
    }

    /// A test client whose requests arrive on the returned receiver, and
    /// whose responses never come.
    pub(crate) fn new_for_test_with_requests(
        local_domain_id: DomainId,
        client_id: ClientId,
        view_id: ClientViewId,
    ) -> (Self, Receiver<ReaderMessage>) {
        let (sender, requests) = smol::channel::unbounded();
        let client = Self {
            sender,
            local_domain_id: Some(local_domain_id),
            client_id,
            view_id,
            client_domain_config: ClientDomainConfig::Unix(UnixDomain::default()),
            is_reconnectable: false,
            is_local: false,
        };
        (client, requests)
    }
}

#[cfg(test)]
impl ReaderMessage {
    /// The request a test client was asked to send. A request waiting for
    /// a response gets an error, so that its task ends with the test.
    pub(crate) fn into_request(self) -> Option<Pdu> {
        match self {
            ReaderMessage::SendPdu { pdu, promise } => {
                promise
                    .try_send(Err(anyhow!("test client sends nothing")))
                    .ok();
                Some(pdu)
            }
            ReaderMessage::SendPduNoWait { pdu } => Some(pdu),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_decode_mismatch_on_version_probe() {
        let err = anyhow!("Error while decoding response pdu: Invalid Bool Encoding");
        assert!(is_likely_version_probe_decode_mismatch(&err));
    }

    #[test]
    fn version_probe_message_mentions_stale_mux_server() {
        let err = Err::<(), _>(anyhow!(
            "Error while decoding response pdu: Invalid Bool Encoding"
        ))
        .context(VersionProbeStepMarker {
            step: VersionProbeStep::GetCodecVersion,
        })
        .unwrap_err();
        let msg = format_version_probe_error(&err);
        assert!(msg.contains("could not be decoded"));
        assert!(msg.contains("mismatched mux server"));
        assert!(msg.contains("Restart or redeploy the mux server"));
    }

    #[test]
    fn version_probe_timeout_mentions_client_registration_step() {
        let err = Err::<(), _>(VersionProbeTimeout {
            step: VersionProbeStep::SetClientId,
        })
        .context(VersionProbeStepMarker {
            step: VersionProbeStep::SetClientId,
        })
        .unwrap_err();
        let msg = format_version_probe_error(&err);
        assert!(msg.contains("acknowledge client registration"));
        assert!(msg.contains("SSH/proxy connection stalled"));
    }

    #[test]
    fn version_probe_decode_mismatch_mentions_registration_step() {
        let err = Err::<(), _>(anyhow!(
            "Error while decoding response pdu: InvalidTagEncoding"
        ))
        .context(VersionProbeStepMarker {
            step: VersionProbeStep::SetClientId,
        })
        .unwrap_err();
        let msg = format_version_probe_error(&err);
        assert!(msg.contains("registering the client with the server"));
        assert!(!msg.contains("first protocol reply"));
    }
}
