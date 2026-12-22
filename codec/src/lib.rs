//! encode and decode the frames for the mux protocol.
//! The frames include the length of a PDU as well as an identifier
//! that informs us how to decode it.  The length, ident and serial
//! number are encoded using a variable length integer encoding.
//! Rather than rely solely on serde to serialize and deserialize an
//! enum, we encode the enum variants with a version/identifier tag
//! for ourselves.  This will make it a little easier to manage
//! client and server instances that are built from different versions
//! of this code; in this way the client and server can more gracefully
//! manage unknown enum variants.
#![allow(dead_code)]
#![allow(clippy::range_plus_one)]

use anyhow::{bail, Context as _, Error};
use config::keyassignment::{PaneDirection, ScrollbackEraseMode};
use mux::agent::{AgentMetadata, AgentSnapshot, AgentTabBadgeState};
use mux::agent_admission::{
    AgentAdmissionReceipt, AgentApiCapabilities, AgentCatalog, AgentPromptAdmissionRequest,
};
use mux::agent_approval::{AgentApprovalResolution, AgentApprovalResolutionRequest};
use mux::agent_event::AgentEventPage;
use mux::agent_request::AgentRequest;
use mux::agent_service::AgentOutputPage;
use mux::client::{ClientId, ClientInfo, ClientViewId, ClientWindowViewState};
pub use mux::codex_app_server::{PrepareCodexLaunch, PreparedCodexLaunch};
use mux::pane::PaneId;
use mux::renderable::{RenderableDimensions, StableCursorPosition};
use mux::tab::{PaneNode, SerdeUrl, SplitRequest, TabId};
use mux::window::WindowId;
use portable_pty::CommandBuilder;
use rangeset::*;
use serde::{Deserialize, Serialize};
use smol::io::AsyncWriteExt;
use smol::prelude::*;
use std::collections::HashMap;
use std::convert::TryInto;
use std::io::Cursor;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use termwiz::hyperlink::Hyperlink;
use termwiz::image::{ImageData, TextureCoordinate};
use termwiz::surface::{Line, SequenceNo};
use thiserror::Error;
use wakterm_term::color::ColorPalette;
use wakterm_term::{Alert, ClipboardSelection, StableRowIndex, TerminalSize};

#[derive(Error, Debug)]
#[error("Corrupt Response: {0}")]
pub struct CorruptResponse(String);

/// Returns the encoded length of the leb128 representation of value
fn encoded_length(value: u64) -> usize {
    struct NullWrite {}
    impl std::io::Write for NullWrite {
        fn write(&mut self, buf: &[u8]) -> std::result::Result<usize, std::io::Error> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::result::Result<(), std::io::Error> {
            Ok(())
        }
    }

    leb128::write::unsigned(&mut NullWrite {}, value).unwrap()
}

const COMPRESSED_MASK: u64 = 1 << 63;

fn encode_raw_as_vec(
    ident: u64,
    serial: u64,
    data: &[u8],
    is_compressed: bool,
) -> anyhow::Result<Vec<u8>> {
    let len = data.len() + encoded_length(ident) + encoded_length(serial);
    let masked_len = if is_compressed {
        (len as u64) | COMPRESSED_MASK
    } else {
        len as u64
    };

    // Double-buffer the data; since we run with nodelay enabled, it is
    // desirable for the write to be a single packet (or at least, for
    // the header portion to go out in a single packet)
    let mut buffer = Vec::with_capacity(len + encoded_length(masked_len));

    leb128::write::unsigned(&mut buffer, masked_len).context("writing pdu len")?;
    leb128::write::unsigned(&mut buffer, serial).context("writing pdu serial")?;
    leb128::write::unsigned(&mut buffer, ident).context("writing pdu ident")?;
    buffer.extend_from_slice(data);

    if is_compressed {
        metrics::histogram!("pdu.encode.compressed.size").record(buffer.len() as f64);
    } else {
        metrics::histogram!("pdu.encode.size").record(buffer.len() as f64);
    }

    Ok(buffer)
}

/// Encode a frame.  If the data is compressed, the high bit of the length
/// is set to indicate that.  The data written out has the format:
/// tagged_len: leb128  (u64 msb is set if data is compressed)
/// serial: leb128
/// ident: leb128
/// data bytes
fn encode_raw<W: std::io::Write>(
    ident: u64,
    serial: u64,
    data: &[u8],
    is_compressed: bool,
    mut w: W,
) -> anyhow::Result<usize> {
    let buffer = encode_raw_as_vec(ident, serial, data, is_compressed)?;
    w.write_all(&buffer).context("writing pdu data buffer")?;
    Ok(buffer.len())
}

async fn encode_raw_async<W: Unpin + AsyncWriteExt>(
    ident: u64,
    serial: u64,
    data: &[u8],
    is_compressed: bool,
    w: &mut W,
) -> anyhow::Result<usize> {
    let buffer = encode_raw_as_vec(ident, serial, data, is_compressed)?;
    w.write_all(&buffer)
        .await
        .context("writing pdu data buffer")?;
    Ok(buffer.len())
}

/// Read a single leb128 encoded value from the stream
async fn read_u64_async<R>(r: &mut R) -> anyhow::Result<u64>
where
    R: Unpin + AsyncRead + std::fmt::Debug,
{
    let mut buf = vec![];
    loop {
        let mut byte = [0u8];
        let nread = r.read(&mut byte).await?;
        if nread == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "EOF while reading leb128 encoded value",
            )
            .into());
        }
        buf.push(byte[0]);

        match leb128::read::unsigned(&mut buf.as_slice()) {
            Ok(n) => {
                return Ok(n);
            }
            Err(leb128::read::Error::IoError(_)) => continue,
            Err(leb128::read::Error::Overflow) => anyhow::bail!("leb128 is too large"),
        }
    }
}

/// Read a single leb128 encoded value from the stream
fn read_u64<R: std::io::Read>(mut r: R) -> anyhow::Result<u64> {
    leb128::read::unsigned(&mut r)
        .map_err(|err| match err {
            leb128::read::Error::IoError(ioerr) => anyhow::Error::new(ioerr),
            err => anyhow::Error::new(err),
        })
        .context("reading leb128")
}

#[derive(Debug)]
struct Decoded {
    ident: u64,
    serial: u64,
    data: Vec<u8>,
    is_compressed: bool,
}

/// Decode a frame.
/// See encode_raw() for the frame format.
async fn decode_raw_async<R: Unpin + AsyncRead + std::fmt::Debug>(
    r: &mut R,
    max_serial: Option<u64>,
) -> anyhow::Result<Decoded> {
    let len = read_u64_async(r)
        .await
        .context("decode_raw_async failed to read PDU length")?;
    let (len, is_compressed) = if (len & COMPRESSED_MASK) != 0 {
        (len & !COMPRESSED_MASK, true)
    } else {
        (len, false)
    };
    let serial = read_u64_async(r)
        .await
        .context("decode_raw_async failed to read PDU serial")?;
    if let Some(max_serial) = max_serial {
        if serial > max_serial && max_serial > 0 {
            return Err(CorruptResponse(format!(
                "decode_raw_async: serial {serial} is implausibly large \
                (bigger than {max_serial})"
            ))
            .into());
        }
    }
    let ident = read_u64_async(r)
        .await
        .context("decode_raw_async failed to read PDU ident")?;
    let data_len =
        match (len as usize).overflowing_sub(encoded_length(ident) + encoded_length(serial)) {
            (_, true) => {
                return Err(CorruptResponse(format!(
                    "decode_raw_async: sizes don't make sense: \
                    len:{len} serial:{serial} (enc={}) ident:{ident} (enc={})",
                    encoded_length(serial),
                    encoded_length(ident)
                ))
                .into());
            }
            (data_len, false) => data_len,
        };

    if data_len > MAX_PDU_SIZE {
        return Err(CorruptResponse(format!(
            "decode_raw_async: PDU data_len {} exceeds MAX_PDU_SIZE {} \
            (len:{} serial:{} ident:{})",
            data_len, MAX_PDU_SIZE, len, serial, ident
        ))
        .into());
    }

    if is_compressed {
        metrics::histogram!("pdu.decode.compressed.size").record(data_len as f64);
    } else {
        metrics::histogram!("pdu.decode.size").record(data_len as f64);
    }

    let mut data = vec![0u8; data_len];
    r.read_exact(&mut data).await.with_context(|| {
        format!(
            "decode_raw_async failed to read {} bytes of data \
            for PDU of length {} with serial={} ident={}",
            data_len, len, serial, ident
        )
    })?;
    Ok(Decoded {
        ident,
        serial,
        data,
        is_compressed,
    })
}

/// Decode a frame.
/// See encode_raw() for the frame format.
fn decode_raw<R: std::io::Read>(mut r: R) -> anyhow::Result<Decoded> {
    let len = read_u64(r.by_ref()).context("reading PDU length")?;
    let (len, is_compressed) = if (len & COMPRESSED_MASK) != 0 {
        (len & !COMPRESSED_MASK, true)
    } else {
        (len, false)
    };
    let serial = read_u64(r.by_ref()).context("reading PDU serial")?;
    let ident = read_u64(r.by_ref()).context("reading PDU ident")?;
    let data_len =
        match (len as usize).overflowing_sub(encoded_length(ident) + encoded_length(serial)) {
            (_, true) => {
                anyhow::bail!(
                    "sizes don't make sense: len:{} serial:{} (enc={}) ident:{} (enc={})",
                    len,
                    serial,
                    encoded_length(serial),
                    ident,
                    encoded_length(ident)
                );
            }
            (data_len, false) => data_len,
        };

    if data_len > MAX_PDU_SIZE {
        anyhow::bail!(
            "PDU data_len {} exceeds MAX_PDU_SIZE {} \
            (len:{} serial:{} ident:{})",
            data_len,
            MAX_PDU_SIZE,
            len,
            serial,
            ident
        );
    }

    if is_compressed {
        metrics::histogram!("pdu.decode.compressed.size").record(data_len as f64);
    } else {
        metrics::histogram!("pdu.decode.size").record(data_len as f64);
    }

    let mut data = vec![0u8; data_len];
    r.read_exact(&mut data).with_context(|| {
        format!(
            "reading {} bytes of data for PDU of length {} with serial={} ident={}",
            data_len, len, serial, ident
        )
    })?;
    Ok(Decoded {
        ident,
        serial,
        data,
        is_compressed,
    })
}

#[derive(Debug, PartialEq)]
pub struct DecodedPdu {
    pub serial: u64,
    pub pdu: Pdu,
}

/// If the serialized size is larger than this, then we'll consider compressing it
const COMPRESS_THRESH: usize = 32;

/// Serializes a `Range` as its `(start, end)` pair. The encoding writes a
/// struct's fields in order without their names, so the bytes are the same
/// as a `Range`'s; the pair only keeps the protocol's shape description from
/// confusing ranges of different index types, which serde all names `Range`.
mod range_pair {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::ops::Range;

    pub fn serialize<T: Serialize, S: Serializer>(
        range: &Range<T>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        (&range.start, &range.end).serialize(serializer)
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Range<T>, D::Error> {
        let (start, end) = <(T, T)>::deserialize(deserializer)?;
        Ok(start..end)
    }
}

/// `range_pair` for a list of ranges.
mod range_pairs {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::ops::Range;

    pub fn serialize<T: Serialize, S: Serializer>(
        ranges: &[Range<T>],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(ranges.iter().map(|range| (&range.start, &range.end)))
    }

    pub fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<Range<T>>, D::Error> {
        let pairs = Vec::<(T, T)>::deserialize(deserializer)?;
        Ok(pairs.into_iter().map(|(start, end)| start..end).collect())
    }
}

fn serialize<T: serde::Serialize>(t: &T) -> Result<(Vec<u8>, bool), Error> {
    let mut uncompressed = Vec::new();
    let mut encode = varbincode::Serializer::new(&mut uncompressed);
    t.serialize(&mut encode)?;

    if uncompressed.len() <= COMPRESS_THRESH {
        return Ok((uncompressed, false));
    }
    // It's a little heavy; let's try compressing it
    let mut compressed = Vec::new();
    let mut compress = zstd::Encoder::new(&mut compressed, zstd::DEFAULT_COMPRESSION_LEVEL)?;
    let mut encode = varbincode::Serializer::new(&mut compress);
    t.serialize(&mut encode)?;
    drop(encode);
    compress.finish()?;

    log::debug!(
        "serialized+compress len {} vs {}",
        compressed.len(),
        uncompressed.len()
    );

    if compressed.len() < uncompressed.len() {
        Ok((compressed, true))
    } else {
        Ok((uncompressed, false))
    }
}

fn deserialize<T: serde::de::DeserializeOwned, R: std::io::Read>(
    mut r: R,
    is_compressed: bool,
) -> Result<T, Error> {
    if is_compressed {
        let mut decompress = zstd::Decoder::new(r)?;
        let mut decode = varbincode::Deserializer::new(&mut decompress);
        serde::Deserialize::deserialize(&mut decode).map_err(Into::into)
    } else {
        let mut decode = varbincode::Deserializer::new(&mut r);
        serde::Deserialize::deserialize(&mut decode).map_err(Into::into)
    }
}

macro_rules! pdu {
    ($( $name:ident:$vers:expr),* $(,)?) => {
        #[derive(PartialEq, Debug)]
        pub enum Pdu {
            Invalid{ident: u64},
            $(
                $name($name)
            ,)*
        }

        impl Pdu {
            pub fn encode<W: std::io::Write>(&self, w: W, serial: u64) -> Result<(), Error> {
                match self {
                    Pdu::Invalid{..} => bail!("attempted to serialize Pdu::Invalid"),
                    $(
                        Pdu::$name(s) => {
                            let (data, is_compressed) = serialize(s)?;
                            let encoded_size = encode_raw($vers, serial, &data, is_compressed, w)?;
                            log::debug!("encode {} size={encoded_size}", stringify!($name));
                            metrics::histogram!("pdu.size", "pdu" => stringify!($name)).record(encoded_size as f64);
                            metrics::histogram!("pdu.size.rate", "pdu" => stringify!($name)).record(encoded_size as f64);
                            Ok(())
                        }
                    ,)*
                }
            }

            pub async fn encode_async<W: Unpin + AsyncWriteExt>(&self, w: &mut W, serial: u64) -> Result<(), Error> {
                match self {
                    Pdu::Invalid{..} => bail!("attempted to serialize Pdu::Invalid"),
                    $(
                        Pdu::$name(s) => {
                            let (data, is_compressed) = serialize(s)?;
                            let encoded_size = encode_raw_async($vers, serial, &data, is_compressed, w).await?;
                            log::debug!("encode_async {} size={encoded_size}", stringify!($name));
                            metrics::histogram!("pdu.size", "pdu" => stringify!($name)).record(encoded_size as f64);
                            metrics::histogram!("pdu.size.rate", "pdu" => stringify!($name)).record(encoded_size as f64);
                            Ok(())
                        }
                    ,)*
                }
            }

            /// Traces the serialized shape of every PDU's type, each named
            /// with its PDU identifier, returning the PDUs that could not be
            /// traced with the reason.
            #[cfg(test)]
            pub(crate) fn trace_shapes(
                tracer: &mut serde_reflection::Tracer,
                samples: &serde_reflection::Samples,
            ) -> Vec<(&'static str, String)> {
                let mut failed = Vec::new();
                $(
                    if let Err(err) = tracer.trace_type::<$name>(samples) {
                        failed.push((stringify!($name), err.to_string()));
                    }
                )*
                failed
            }

            pub fn pdu_name(&self) -> &'static str {
                match self {
                    Pdu::Invalid{..} => "Invalid",
                    $(
                        Pdu::$name(_) => {
                            stringify!($name)
                        }
                    ,)*
                }
            }

            pub fn decode<R: std::io::Read>(r: R) -> Result<DecodedPdu, Error> {
                let decoded = decode_raw(r).context("decoding a PDU")?;
                match decoded.ident {
                    $(
                        $vers => {
                            metrics::histogram!("pdu.size", "pdu" => stringify!($name)).record(decoded.data.len() as f64);
                            metrics::histogram!("pdu.size.rate", "pdu" => stringify!($name)).record(decoded.data.len() as f64);
                            Ok(DecodedPdu {
                                serial: decoded.serial,
                                pdu: Pdu::$name(deserialize(decoded.data.as_slice(), decoded.is_compressed)?)
                            })
                        }
                    ,)*
                    _ => {
                        metrics::histogram!("pdu.size", "pdu" => "??").record(decoded.data.len() as f64);
                        metrics::histogram!("pdu.size.rate", "pdu" => "??").record(decoded.data.len() as f64);
                        Ok(DecodedPdu {
                            serial: decoded.serial,
                            pdu: Pdu::Invalid{ident:decoded.ident}
                        })
                    }
                }
            }

            pub async fn decode_async<R>(r: &mut R, max_serial: Option<u64>) -> Result<DecodedPdu, Error>
                where R: std::marker::Unpin,
                      R: AsyncRead,
                      R: std::fmt::Debug
            {
                let decoded = decode_raw_async(r, max_serial).await.context("decoding a PDU")?;
                match decoded.ident {
                    $(
                        $vers => {
                            metrics::histogram!("pdu.size", "pdu" => stringify!($name)).record(decoded.data.len() as f64);
                            Ok(DecodedPdu {
                                serial: decoded.serial,
                                pdu: Pdu::$name(deserialize(decoded.data.as_slice(), decoded.is_compressed)?)
                            })
                        }
                    ,)*
                    _ => {
                        metrics::histogram!("pdu.size", "pdu" => "??").record(decoded.data.len() as f64);
                        Ok(DecodedPdu {
                            serial: decoded.serial,
                            pdu: Pdu::Invalid{ident:decoded.ident}
                        })
                    }
                }
            }
        }
    }
}

/// The overall version of the codec.
/// This must be bumped when backwards incompatible changes
/// are made to the types and protocol.
pub const CODEC_VERSION: usize = 79;

/// Maximum size of a single PDU in bytes (64 MiB).
/// Rejects PDUs with a length field larger than this before allocating,
/// defending against OOM from corrupted or malicious length fields.
const MAX_PDU_SIZE: usize = 64 * 1024 * 1024;

// Defines the Pdu enum.
// Each struct has an explicit identifying number.
// This allows removal of obsolete structs,
// and defining newer structs as the protocol evolves.
pdu! {
    ErrorResponse: 0,
    Ping: 1,
    Pong: 2,
    ListPanes: 3,
    ListPanesResponse: 4,
    SpawnResponse: 8,
    WriteToPane: 9,
    UnitResponse: 10,
    SendKeyDown: 11,
    SendMouseEvent: 12,
    SendPaste: 13,
    Resize: 14,
    SetClipboard: 20,
    GetLines: 22,
    GetLinesResponse: 23,
    GetPaneRenderChanges: 24,
    GetPaneRenderChangesResponse: 25,
    GetCodecVersion: 26,
    GetCodecVersionResponse: 27,
    GetTlsCreds: 28,
    GetTlsCredsResponse: 29,
    LivenessResponse: 30,
    SearchScrollbackRequest: 31,
    SearchScrollbackResponse: 32,
    SetPaneZoomed: 33,
    SplitPane: 34,
    KillPane: 35,
    SpawnV2: 36,
    PaneRemoved: 37,
    SetPalette: 38,
    NotifyAlert: 39,
    SetClientId: 40,
    GetClientList: 41,
    GetClientListResponse: 42,
    SetWindowWorkspace: 43,
    WindowWorkspaceChanged: 44,
    SetFocusedPane: 45,
    GetImageCell: 46,
    GetImageCellResponse: 47,
    MovePaneToNewTab: 48,
    MovePaneToNewTabResponse: 49,
    ActivatePaneDirection: 50,
    GetPaneRenderableDimensions: 51,
    GetPaneRenderableDimensionsResponse: 52,
    PaneFocused: 53,
    TabResized: 54,
    TabAddedToWindow: 55,
    TabTitleChanged: 56,
    WindowTitleChanged: 57,
    RenameWorkspace: 58,
    EraseScrollbackRequest: 59,
    GetPaneDirection: 60,
    GetPaneDirectionResponse: 61,
    AdjustPaneSize: 62,
    ResizeTab: 63,
    RotatePanes: 64,
    SetClientActiveTab: 65,
    ListAgents: 66,
    ListAgentsResponse: 67,
    SetAgentMetadata: 68,
    ClearAgentMetadata: 69,
    ListAgentsCached: 70,
    ListAgentsCachedResponse: 71,
    SetTabOrder: 72,
    TabOrderChanged: 73,
    SubmitAgentRequest: 74,
    SubmitAgentRequestResponse: 75,
    GetAgentRequest: 76,
    GetAgentRequestResponse: 77,
    ListAgentRequestEvents: 78,
    ListAgentRequestEventsResponse: 79,
    CancelAgentRequest: 80,
    CancelAgentRequestResponse: 81,
    ReadAgentOutput: 82,
    ReadAgentOutputResponse: 83,
    GetAgentApiCapabilities: 84,
    GetAgentApiCapabilitiesResponse: 85,
    ListAgentApiCatalog: 86,
    ListAgentApiCatalogResponse: 87,
    AdmitAgentPrompt: 88,
    AdmitAgentPromptResponse: 89,
    ReadAgentEvents: 90,
    ReadAgentEventsResponse: 91,
    PrepareCodexLaunch: 92,
    PreparedCodexLaunch: 93,
    SetParkedTabs: 94,
    ParkedTabsChanged: 95,
    AcknowledgeAgentAttention: 96,
    AgentMetadataChanged: 97,
    GetPaneStatus: 98,
    GetPaneStatusResponse: 99,
    PromoteCodexAppServer: 100,
    ResolveAgentApproval: 101,
    ResolveAgentApprovalResponse: 102,
    SubmitTypedInput: 103,
    CreateAgentReminder: 104,
    AgentReminderResponse: 105,
    ListAgentReminders: 106,
    ListAgentRemindersResponse: 107,
    CancelAgentReminder: 108,
    CancelAgentReminderResponse: 109,
    PrepareAgentInputBox: 110,
    PrepareAgentInputBoxResponse: 111,
    SubmitTypedInputResponse: 112,
    SetWindowSize: 113,
    SendQueuedNow: 114,
    SendQueuedNowResponse: 115,
}

impl Pdu {
    /// Returns true if this type of Pdu represents action taken
    /// directly by a user, rather than background traffic on
    /// a live connection
    pub fn is_user_input(&self) -> bool {
        match self {
            Self::WriteToPane(_)
            | Self::SendKeyDown(_)
            | Self::SendMouseEvent(_)
            | Self::SendPaste(_)
            | Self::Resize(_)
            | Self::SetWindowSize(SetWindowSize { in_use: true, .. })
            | Self::SetClipboard(_)
            | Self::SetPaneZoomed(_)
            | Self::SetTabOrder(_)
            | Self::SetParkedTabs(_)
            | Self::AcknowledgeAgentAttention(_)
            | Self::SpawnV2(_)
            | Self::SetAgentMetadata(_)
            | Self::ClearAgentMetadata(_)
            | Self::SubmitAgentRequest(_)
            | Self::AdmitAgentPrompt(_)
            | Self::CancelAgentRequest(_)
            | Self::PrepareCodexLaunch(_)
            | Self::PromoteCodexAppServer(_)
            | Self::ResolveAgentApproval(_) => true,
            _ => false,
        }
    }

    pub fn stream_decode(buffer: &mut Vec<u8>) -> anyhow::Result<Option<DecodedPdu>> {
        let mut cursor = Cursor::new(buffer.as_slice());
        match Self::decode(&mut cursor) {
            Ok(decoded) => {
                let consumed = cursor.position() as usize;
                let remain = buffer.len() - consumed;
                // Remove `consumed` bytes from the start of the vec.
                // This is safe because the vec is just bytes and we are
                // constrained the offsets accordingly.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        buffer.as_ptr().add(consumed),
                        buffer.as_mut_ptr(),
                        remain,
                    );
                }
                buffer.truncate(remain);
                Ok(Some(decoded))
            }
            Err(err) => {
                if let Some(ioerr) = err.root_cause().downcast_ref::<std::io::Error>() {
                    match ioerr.kind() {
                        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::WouldBlock => {
                            return Ok(None);
                        }
                        _ => {}
                    }
                } else {
                    log::error!("not an ioerror in stream_decode: {:?}", err);
                }
                Err(err)
            }
        }
    }

    pub fn try_read_and_decode<R: std::io::Read>(
        r: &mut R,
        buffer: &mut Vec<u8>,
    ) -> anyhow::Result<Option<DecodedPdu>> {
        loop {
            if let Some(decoded) =
                Self::stream_decode(buffer).context("stream_decode of buffer for PDU")?
            {
                return Ok(Some(decoded));
            }

            let mut buf = [0u8; 4096];
            let size = match r.read(&mut buf) {
                Ok(size) => size,
                Err(err) => {
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        return Ok(None);
                    }
                    return Err(err.into());
                }
            };
            if size == 0 {
                return Err(
                    std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "End Of File").into(),
                );
            }

            buffer.extend_from_slice(&buf[0..size]);
        }
    }

    pub fn pane_id(&self) -> Option<PaneId> {
        match self {
            Pdu::GetPaneRenderChangesResponse(GetPaneRenderChangesResponse { pane_id, .. })
            | Pdu::SetPalette(SetPalette { pane_id, .. })
            | Pdu::NotifyAlert(NotifyAlert { pane_id, .. })
            | Pdu::SetClipboard(SetClipboard { pane_id, .. })
            | Pdu::PaneFocused(PaneFocused { pane_id })
            | Pdu::PaneRemoved(PaneRemoved { pane_id }) => Some(*pane_id),
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct UnitResponse {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ErrorResponse {
    pub reason: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetCodecVersion {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetCodecVersionResponse {
    pub codec_vers: usize,
    pub version_string: String,
    pub executable_path: PathBuf,
    pub config_file_path: Option<PathBuf>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct Ping {}
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct Pong {}

/// Requests a client certificate to authenticate against
/// the TLS based server
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetTlsCreds {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetTlsCredsResponse {
    /// The signing certificate
    pub ca_cert_pem: String,
    /// A client authentication certificate and private
    /// key, PEM encoded
    pub client_cert_pem: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListPanes {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneStatus {}

#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct SetTabOrder {
    pub window_id: WindowId,
    pub tab_ids: Vec<TabId>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct TabOrderChanged {
    pub window_id: WindowId,
    pub tab_ids: Vec<TabId>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct SetParkedTabs {
    pub window_id: WindowId,
    pub tab_ids: Vec<TabId>,
    pub parked_tab_ids: Vec<TabId>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct ParkedTabsChanged {
    pub window_id: WindowId,
    pub tab_ids: Vec<TabId>,
    pub parked_tab_ids: Vec<TabId>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug, Clone)]
pub struct AcknowledgeAgentAttention {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgents {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentsResponse {
    pub agents: Vec<AgentSnapshot>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentsCached {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentsCachedResponse {
    pub agents: Vec<AgentSnapshot>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SubmitAgentRequest {
    pub pane_id: PaneId,
    pub request_id: String,
    pub prompt: String,
    pub paste: bool,
    pub timeout_ms: u64,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SubmitAgentRequestResponse {
    pub request: AgentRequest,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetAgentRequest {
    pub request_id: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetAgentRequestResponse {
    pub request: Option<AgentRequest>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentRequestEvents {
    pub after_sequence: u64,
    pub limit: usize,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentRequestEventsResponse {
    pub requests: Vec<AgentRequest>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct CancelAgentRequest {
    pub request_id: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct CancelAgentRequestResponse {
    pub request: AgentRequest,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ReadAgentOutput {
    pub agent_id: String,
    pub cursor: Option<String>,
    pub limit: u32,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ReadAgentOutputResponse {
    pub page: AgentOutputPage,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetAgentApiCapabilities {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetAgentApiCapabilitiesResponse {
    pub capabilities: AgentApiCapabilities,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentApiCatalog {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentApiCatalogResponse {
    pub catalog: AgentCatalog,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct AdmitAgentPrompt {
    pub request: AgentPromptAdmissionRequest,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct AdmitAgentPromptResponse {
    pub receipt: AgentAdmissionReceipt,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ReadAgentEvents {
    pub after_sequence: u64,
    pub limit: u32,
    #[serde(default)]
    pub wait_ms: u32,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ReadAgentEventsResponse {
    pub page: AgentEventPage,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ResolveAgentApproval {
    pub resolution: AgentApprovalResolutionRequest,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ResolveAgentApprovalResponse {
    pub resolution: AgentApprovalResolution,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListPanesResponse {
    pub tabs: Vec<PaneNode>,
    pub tab_titles: Vec<String>,
    pub effective_tab_titles: Vec<String>,
    pub tab_badges: Vec<AgentTabBadgeState>,
    pub agents: Vec<AgentSnapshot>,
    pub tab_rss_bytes: HashMap<TabId, u64>,
    pub parked_tab_ids: Vec<TabId>,
    pub window_titles: HashMap<WindowId, String>,
    pub client_window_view_state: HashMap<WindowId, ClientWindowViewState>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneStatusResponse {
    pub sampled_at_ms: u64,
    pub agents: Vec<AgentSnapshot>,
    pub tab_rss_bytes: HashMap<TabId, u64>,
    pub codex_process_memory: Option<mux::codex_process_memory::CodexProcessMemory>,
}

impl ListPanesResponse {
    pub fn resolve_spawn_context(
        &self,
        pane_id: Option<PaneId>,
        window_id: Option<WindowId>,
    ) -> (Option<WindowId>, Option<TerminalSize>) {
        if let Some(pane_id) = pane_id {
            for tabroot in &self.tabs {
                let root_size = tabroot.root_size();
                let mut cursor = tabroot.clone().into_tree().cursor();

                loop {
                    if let Some(entry) = cursor.leaf_mut() {
                        if entry.pane_id == pane_id {
                            return (Some(entry.window_id), root_size);
                        }
                    }
                    match cursor.preorder_next() {
                        Ok(c) => cursor = c,
                        Err(_) => break,
                    }
                }
            }
        }

        if let Some(window_id) = window_id {
            for tabroot in &self.tabs {
                if let Some((tab_window_id, _tab_id)) = tabroot.window_and_tab_ids() {
                    if tab_window_id == window_id {
                        return (Some(window_id), tabroot.root_size());
                    }
                }
            }
        }

        (None, None)
    }
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SplitPane {
    pub pane_id: PaneId,
    pub split_request: SplitRequest,
    pub command: Option<CommandBuilder>,
    pub command_dir: Option<String>,
    pub domain: config::keyassignment::SpawnTabDomain,
    /// Instead of spawning a command, move the specified
    /// pane into the new split target
    pub move_pane_id: Option<PaneId>,
    /// The client's known size for the tab containing the pane.
    /// If provided, the server resizes the tab to this size before
    /// splitting, ensuring the split uses the client's actual
    /// dimensions rather than the server's potentially stale size.
    #[serde(default)]
    pub tab_size: Option<TerminalSize>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetAgentMetadata {
    pub pane_id: PaneId,
    pub metadata: AgentMetadata,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ClearAgentMetadata {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct PromoteCodexAppServer {
    pub pane_id: PaneId,
    pub thread_id: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct MovePaneToNewTab {
    pub pane_id: PaneId,
    pub window_id: Option<WindowId>,
    pub workspace_for_new_window: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct MovePaneToNewTabResponse {
    pub tab_id: TabId,
    pub window_id: WindowId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SpawnV2 {
    pub domain: config::keyassignment::SpawnTabDomain,
    /// If None, create a new window for this new tab
    pub window_id: Option<WindowId>,
    /// Explicit source pane for existing-window spawns.
    /// Required when `window_id` is set.
    pub current_pane_id: Option<PaneId>,
    pub command: Option<CommandBuilder>,
    pub command_dir: Option<String>,
    /// The authoritative target tab size supplied by the caller.
    /// For existing-window spawns this should be the current live
    /// size of the source tab; for new-window spawns this is the
    /// desired initial size of the new tab.
    pub size: TerminalSize,
    pub workspace: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct PaneRemoved {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct KillPane {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SpawnResponse {
    pub tab_id: TabId,
    pub pane_id: PaneId,
    pub window_id: WindowId,
    pub size: TerminalSize,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct WriteToPane {
    pub pane_id: PaneId,
    pub data: Vec<u8>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct CreateAgentReminder {
    pub reminder: mux::agent_reminder::AgentReminder,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct AgentReminderResponse {
    pub reminder: mux::agent_reminder::AgentReminder,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentReminders {}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ListAgentRemindersResponse {
    pub reminders: Vec<mux::agent_reminder::AgentReminder>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct CancelAgentReminder {
    pub id: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct CancelAgentReminderResponse {
    pub cancelled: bool,
}

/// Asks whether a message written to an agent's pane now would arrive alone
/// in its input box, and sets aside a draft that nobody is typing.
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct PrepareAgentInputBox {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct PrepareAgentInputBoxResponse {
    /// Why nothing may be written, or None when the box is ready.
    pub blocked: Option<String>,
    /// Whether a draft was moved out of the box. The harness restores it
    /// after the next prompt is submitted.
    pub draft_stashed: bool,
}

/// The answer to `SubmitTypedInput`.
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SubmitTypedInputResponse {
    /// Why Enter was not pressed and the typed text was taken back out of
    /// the input box, leaving nothing delivered, or None once Enter was
    /// pressed.
    pub taken_back: Option<String>,
}

/// Presses Enter in a pane once it has redrawn what was just typed into it,
/// so that the program has finished taking the typed input.
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SubmitTypedInput {
    pub pane_id: PaneId,
}

/// Asks for the message with this hash, submitted to an agent during a turn
/// and queued by it, to be read by that turn at once rather than after its
/// running tool calls, where the harness has a key for that.
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SendQueuedNow {
    pub pane_id: PaneId,
    pub input_sha256: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SendQueuedNowResponse {
    /// Why the key was not pressed, leaving the message as it was, or None
    /// once it was pressed.
    pub not_pressed: Option<String>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SendPaste {
    pub pane_id: PaneId,
    pub data: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SendKeyDown {
    pub pane_id: TabId,
    pub event: termwiz::input::KeyEvent,
    pub input_serial: InputSerial,
}

/// InputSerial is used to sequence input requests with output events.
/// It started life as a monotonic sequence number but evolved into
/// the number of milliseconds since the unix epoch.
#[derive(Deserialize, Serialize, PartialEq, Eq, Debug, Clone, Copy, PartialOrd, Ord)]
pub struct InputSerial(u64);

impl InputSerial {
    pub const fn empty() -> Self {
        Self(0)
    }

    pub fn now() -> Self {
        std::time::SystemTime::now().into()
    }

    pub fn elapsed_millis(&self) -> u64 {
        let now = InputSerial::now();
        now.0 - self.0
    }
}

impl From<std::time::SystemTime> for InputSerial {
    fn from(val: std::time::SystemTime) -> Self {
        let duration = val
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .expect("SystemTime before unix epoch?");
        let millis: u64 = duration
            .as_millis()
            .try_into()
            .expect("millisecond count to fit in u64");
        InputSerial(millis)
    }
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SendMouseEvent {
    pub pane_id: PaneId,
    pub event: wakterm_term::input::MouseEvent,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetClipboard {
    pub pane_id: PaneId,
    pub clipboard: Option<String>,
    pub selection: ClipboardSelection,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetWindowWorkspace {
    pub window_id: WindowId,
    pub workspace: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct RenameWorkspace {
    pub old_workspace: String,
    pub new_workspace: String,
}

/// This is used both as a notification from server->client
/// and as a configuration request from client->server when
/// the client's preferred configuration changes
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetPalette {
    pub pane_id: PaneId,
    pub palette: ColorPalette,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct NotifyAlert {
    pub pane_id: PaneId,
    pub alert: Alert,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct TabAddedToWindow {
    pub tab_id: TabId,
    pub window_id: WindowId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct AgentMetadataChanged {
    pub pane_id: PaneId,
    pub metadata: Option<AgentMetadata>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct TabResized {
    pub tab_id: TabId,
    /// The tab's new outer size, when the server laid its panes out from
    /// their splits for it, as a client laying out its copy would; None when
    /// the panes were sized one by one, as by a divider drag, so the client
    /// must read the layout back.
    pub size: Option<TerminalSize>,
}

#[derive(Serialize, PartialEq, Debug)]
pub struct TabTitleChanged {
    pub tab_id: TabId,
    pub title: String,
    pub badge: AgentTabBadgeState,
}

impl<'de> Deserialize<'de> for TabTitleChanged {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct TabTitleChangedVisitor;

        impl<'de> serde::de::Visitor<'de> for TabTitleChangedVisitor {
            type Value = TabTitleChanged;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a TabTitleChanged struct")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let tab_id = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let title = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                let badge = seq.next_element()?.unwrap_or_default();

                Ok(TabTitleChanged {
                    tab_id,
                    title,
                    badge,
                })
            }
        }

        deserializer.deserialize_tuple(2, TabTitleChangedVisitor)
    }
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct WindowTitleChanged {
    pub window_id: WindowId,
    pub title: String,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct PaneFocused {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct WindowWorkspaceChanged {
    pub window_id: WindowId,
    pub workspace: String,
}

#[derive(Serialize, PartialEq, Debug)]
pub struct SetClientId {
    pub client_id: ClientId,
    pub view_id: ClientViewId,
    pub is_proxy: bool,
    pub client_version_string: Option<String>,
    /// Whether the client draws the tabs it mirrors, as a GUI does, so that
    /// the tabs its view shows count as shown.
    pub shows_tabs: bool,
}

impl<'de> Deserialize<'de> for SetClientId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SetClientIdVisitor;

        impl<'de> serde::de::Visitor<'de> for SetClientIdVisitor {
            type Value = SetClientId;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a SetClientId struct")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let client_id = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let view_id = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                let is_proxy = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(2, &self))?;
                // Fields an older client does not send end its payload early.
                let client_version_string = seq.next_element().ok().flatten().unwrap_or_default();
                let shows_tabs = seq.next_element().ok().flatten().unwrap_or_default();

                Ok(SetClientId {
                    client_id,
                    view_id,
                    is_proxy,
                    client_version_string,
                    shows_tabs,
                })
            }
        }

        deserializer.deserialize_tuple(5, SetClientIdVisitor)
    }
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetFocusedPane {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetClientActiveTab {
    pub window_id: WindowId,
    pub tab_id: TabId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetClientList;

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetClientListResponse {
    pub clients: Vec<ClientInfo>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct Resize {
    pub containing_tab_id: TabId,
    pub pane_id: PaneId,
    pub size: TerminalSize,
}

/// The outer size of the client's window that shows the server's window
/// `window_id`, as on attach, after a window resize or a font size change,
/// and when the window gains focus. The server sizes each tab of the window
/// to the window of the client showing it, or, when several show it, of the
/// one that most recently had input. With `in_use`, sent when the window
/// gains focus or the user resizes it, it counts as input; without it, as
/// when a window first shows the server's tabs or reconnects, it only
/// records the size.
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetWindowSize {
    pub window_id: WindowId,
    pub size: TerminalSize,
    pub in_use: bool,
}

/// Atomic batch resize: all pane sizes for a tab in one PDU.
/// Prevents interleaving when multiple resize events fire rapidly.
#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ResizeTab {
    pub tab_id: TabId,
    pub pane_sizes: Vec<(PaneId, TerminalSize)>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SetPaneZoomed {
    pub containing_tab_id: TabId,
    pub pane_id: PaneId,
    pub zoomed: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneDirection {
    pub pane_id: PaneId,
    pub direction: PaneDirection,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct AdjustPaneSize {
    pub pane_id: PaneId,
    pub direction: PaneDirection,
    pub amount: usize,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct RotatePanes {
    pub tab_id: TabId,
    pub clockwise: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneDirectionResponse {
    pub pane_id: Option<PaneId>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct ActivatePaneDirection {
    pub pane_id: PaneId,
    pub direction: PaneDirection,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneRenderChanges {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneRenderableDimensions {
    pub pane_id: PaneId,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneRenderableDimensionsResponse {
    pub pane_id: PaneId,
    pub cursor_position: StableCursorPosition,
    pub dimensions: RenderableDimensions,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct LivenessResponse {
    pub pane_id: PaneId,
    pub is_alive: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetPaneRenderChangesResponse {
    pub pane_id: PaneId,
    pub mouse_grabbed: bool,
    pub alt_screen_active: bool,
    pub cursor_position: StableCursorPosition,
    pub dimensions: RenderableDimensions,
    #[serde(with = "range_pairs")]
    pub dirty_lines: Vec<Range<StableRowIndex>>,
    pub title: String,
    pub working_dir: Option<SerdeUrl>,
    /// Lines that the server thought we'd almost certainly
    /// want to fetch as soon as we received this response
    pub bonus_lines: SerializedLines,

    pub input_serial: Option<InputSerial>,
    pub seqno: SequenceNo,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetLines {
    pub pane_id: PaneId,
    #[serde(with = "range_pairs")]
    pub lines: Vec<Range<StableRowIndex>>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
struct CellCoordinates {
    line_idx: usize,
    #[serde(with = "range_pair")]
    cols: Range<usize>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
struct LineHyperlink {
    link: Hyperlink,
    coords: Vec<CellCoordinates>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct SerializedImageCell {
    pub line_idx: StableRowIndex,
    pub cell_idx: usize,
    // The following fields are taken from termwiz::image::ImageCell
    pub top_left: TextureCoordinate,
    pub bottom_right: TextureCoordinate,
    /// Image::data::hash() for the ImageCell::data field
    pub data_hash: [u8; 32],
    pub z_index: i32,
    pub padding_left: u16,
    pub padding_top: u16,
    pub padding_right: u16,
    pub padding_bottom: u16,
    pub image_id: Option<u32>,
    pub placement_id: Option<u32>,
}

/// What's all this?
/// Cells hold references to Arc<Hyperlink> and it is important to us to
/// maintain identity of the hyperlinks in the individual cells, while also
/// only sending a single copy of the associated URL.
/// This section of code extracts the hyperlinks from the cells and builds
/// up a mapping that can be used to restore the identity when the `lines()`
/// method is called.
#[derive(Deserialize, Serialize, PartialEq, Debug, Default)]
pub struct SerializedLines {
    lines: Vec<(StableRowIndex, Line)>,
    hyperlinks: Vec<LineHyperlink>,
    images: Vec<SerializedImageCell>,
}

impl SerializedLines {
    /// Reconsitute hyperlinks or other attributes that were decomposed for
    /// serialization, and return the line data.
    pub fn extract_data(self) -> (Vec<(StableRowIndex, Line)>, Vec<SerializedImageCell>) {
        let lines = if self.hyperlinks.is_empty() {
            self.lines
        } else {
            let mut lines = self.lines;

            for link in self.hyperlinks {
                let url = Arc::new(link.link);

                for coord in link.coords {
                    if let Some((_, line)) = lines.get_mut(coord.line_idx) {
                        if let Some(cells) =
                            line.cells_mut_for_attr_changes_only().get_mut(coord.cols)
                        {
                            for cell in cells {
                                cell.attrs_mut().set_hyperlink(Some(Arc::clone(&url)));
                            }
                        }
                    }
                }
            }

            lines
        };
        (lines, self.images)
    }
}

impl From<Vec<(StableRowIndex, Line)>> for SerializedLines {
    fn from(mut lines: Vec<(StableRowIndex, Line)>) -> Self {
        let mut hyperlinks = vec![];
        let mut images = vec![];

        for (line_idx, (stable_row_idx, line)) in lines.iter_mut().enumerate() {
            let mut current_link: Option<Arc<Hyperlink>> = None;
            let mut current_range = 0..0;

            for (x, cell) in line
                .cells_mut_for_attr_changes_only()
                .iter_mut()
                .enumerate()
            {
                // Unset the hyperlink on the cell, if any, and record that
                // in the hyperlinks data for later restoration.
                if let Some(link) = cell.attrs_mut().hyperlink().map(Arc::clone) {
                    cell.attrs_mut().set_hyperlink(None);
                    match current_link.as_ref() {
                        Some(current) if Arc::ptr_eq(&current, &link) => {
                            // Continue the current streak
                            current_range = range_union(current_range, x..x + 1);
                        }
                        Some(prior) => {
                            // It's a different URL, push the current data and start a new one
                            hyperlinks.push(LineHyperlink {
                                link: (**prior).clone(),
                                coords: vec![CellCoordinates {
                                    line_idx,
                                    cols: current_range,
                                }],
                            });
                            current_range = x..x + 1;
                            current_link = Some(link);
                        }
                        None => {
                            // Starting a new streak
                            current_range = x..x + 1;
                            current_link = Some(link);
                        }
                    }
                } else if let Some(link) = current_link.take() {
                    // Wrap up a prior streak
                    hyperlinks.push(LineHyperlink {
                        link: (*link).clone(),
                        coords: vec![CellCoordinates {
                            line_idx,
                            cols: current_range,
                        }],
                    });
                    current_range = 0..0;
                }

                if let Some(cell_images) = cell.attrs().images() {
                    for imcell in cell_images {
                        let (padding_left, padding_top, padding_right, padding_bottom) =
                            imcell.padding();
                        images.push(SerializedImageCell {
                            line_idx: *stable_row_idx,
                            cell_idx: x,
                            top_left: imcell.top_left(),
                            bottom_right: imcell.bottom_right(),
                            z_index: imcell.z_index(),
                            padding_left,
                            padding_top,
                            padding_right,
                            padding_bottom,
                            image_id: imcell.image_id(),
                            placement_id: imcell.placement_id(),
                            data_hash: imcell.image_data().hash(),
                        });
                    }
                }
                cell.attrs_mut().clear_images();
            }
            if let Some(link) = current_link.take() {
                // Wrap up final streak
                hyperlinks.push(LineHyperlink {
                    link: (*link).clone(),
                    coords: vec![CellCoordinates {
                        line_idx,
                        cols: current_range,
                    }],
                });
            }
        }

        Self {
            lines,
            hyperlinks,
            images,
        }
    }
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetLinesResponse {
    pub pane_id: PaneId,
    pub lines: SerializedLines,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct EraseScrollbackRequest {
    pub pane_id: PaneId,
    pub erase_mode: ScrollbackEraseMode,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SearchScrollbackRequest {
    pub pane_id: PaneId,
    pub pattern: mux::pane::Pattern,
    #[serde(with = "range_pair")]
    pub range: Range<StableRowIndex>,
    pub limit: Option<u32>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct SearchScrollbackResponse {
    pub results: Vec<mux::pane::SearchResult>,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetImageCell {
    pub pane_id: PaneId,
    pub line_idx: StableRowIndex,
    pub cell_idx: usize,
    pub data_hash: [u8; 32],
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
pub struct GetImageCellResponse {
    pub pane_id: PaneId,
    pub data: Option<Arc<ImageData>>,
}

#[cfg(test)]
mod test {
    use super::*;

    /// Traces the serialized shape of every PDU into one registry: each
    /// struct's fields in order and each enum's variants in order, which is
    /// what the encoding depends on. An enum nested in a PDU shows one more
    /// variant each time its unfinished mark is cleared and the PDUs are
    /// traced again, so the trace repeats until every enum is complete.
    fn protocol_shapes() -> serde_reflection::Registry {
        let mut enums = std::collections::BTreeSet::<String>::new();
        loop {
            // The tracer feeds every string these values: a timestamp for
            // borrowed strings and a URL for owned ones, which parse.
            let mut tracer = serde_reflection::Tracer::new(
                serde_reflection::TracerConfig::default()
                    .record_samples_for_structs(true)
                    .default_borrowed_str_value("1970-01-01T00:00:00Z")
                    .default_string_value("file:///".to_string()),
            );
            let mut samples = serde_reflection::Samples::new();
            // The palette insists on its 256 entries.
            tracer
                .trace_value(&mut samples, &wakterm_term::color::ColorPalette::default())
                .unwrap();
            loop {
                let failed = Pdu::trace_shapes(&mut tracer, &samples);
                assert!(
                    failed.is_empty(),
                    "PDUs that could not be traced: {:?}",
                    failed
                );
                let mut unfinished = false;
                for name in &enums {
                    unfinished |= tracer.check_incomplete_enum(name).is_some();
                }
                if !unfinished {
                    break;
                }
            }
            match tracer.registry() {
                Ok(registry) => return registry,
                Err(serde_reflection::Error::MissingVariants(missing)) => {
                    let known = enums.len();
                    enums.extend(missing);
                    assert!(
                        enums.len() > known,
                        "tracing made no progress on {:?}",
                        enums
                    );
                }
                Err(err) => panic!("tracing the protocol failed: {}", err),
            }
        }
    }

    /// The protocol's traced shapes, with the codec version they belong to.
    const PROTOCOL_SHAPES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/protocol-shapes.json");

    // Serde reads an `OsString` as a Unix or a Windows variant depending on
    // the platform, so the recorded shapes are those traced on Unix.
    #[cfg(unix)]
    #[test]
    fn a_protocol_change_comes_with_a_codec_version_bump() {
        let shapes = serde_json::to_value(protocol_shapes()).unwrap();
        let recorded: serde_json::Value = std::fs::read_to_string(PROTOCOL_SHAPES)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(serde_json::Value::Null);
        let recorded_version = recorded["codec_version"].as_u64();
        let changed = recorded["shapes"] != shapes;
        let bumped = recorded_version != Some(CODEC_VERSION as u64);
        if changed && !bumped && recorded_version.is_some() {
            // The types whose shape differs from the recorded one, or that
            // only one side has.
            let empty = serde_json::Map::new();
            let before = recorded["shapes"].as_object().unwrap_or(&empty);
            let after = shapes.as_object().unwrap_or(&empty);
            let differing = before
                .keys()
                .chain(after.keys())
                .filter(|name| before.get(*name) != after.get(*name))
                .collect::<std::collections::BTreeSet<_>>();
            panic!(
                "the protocol's types changed but CODEC_VERSION is still {}; \
                 a client and server built on either side of this change would pass the \
                 version check and then misread each other. Bump CODEC_VERSION, then run \
                 this test with WAKTERM_UPDATE_PROTOCOL_SHAPES=1 to record the new shapes. \
                 Changed: {:?}",
                CODEC_VERSION, differing
            );
        }
        if changed || bumped {
            if std::env::var_os("WAKTERM_UPDATE_PROTOCOL_SHAPES").is_none() {
                panic!(
                    "{} does not record codec version {}'s \
                     shapes; run this test with WAKTERM_UPDATE_PROTOCOL_SHAPES=1 to record them",
                    PROTOCOL_SHAPES, CODEC_VERSION
                );
            }
            let file = serde_json::json!({
                "codec_version": CODEC_VERSION,
                "shapes": shapes,
            });
            std::fs::write(
                PROTOCOL_SHAPES,
                serde_json::to_string_pretty(&file).unwrap() + "\n",
            )
            .unwrap();
        }
    }

    #[test]
    fn a_range_encodes_as_its_pair() {
        #[derive(Serialize)]
        struct Plain {
            one: Range<StableRowIndex>,
            many: Vec<Range<StableRowIndex>>,
        }
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Paired {
            #[serde(with = "range_pair")]
            one: Range<StableRowIndex>,
            #[serde(with = "range_pairs")]
            many: Vec<Range<StableRowIndex>>,
        }
        let plain = Plain {
            one: -3..300,
            many: vec![0..1, 70_000..70_002],
        };
        let paired = Paired {
            one: -3..300,
            many: vec![0..1, 70_000..70_002],
        };
        let bytes = serialize(&paired).unwrap();
        assert_eq!(serialize(&plain).unwrap(), bytes);
        assert_eq!(
            deserialize::<Paired, _>(bytes.0.as_slice(), bytes.1).unwrap(),
            paired
        );
    }

    use mux::tab::{PaneEntry, SplitDirection, SplitDirectionAndSize};
    use std::collections::HashMap;

    #[derive(Deserialize, Serialize, PartialEq, Debug)]
    struct LegacyTabTitleChanged {
        tab_id: TabId,
        title: String,
    }

    fn leaf(window_id: WindowId, tab_id: TabId, pane_id: PaneId, size: TerminalSize) -> PaneNode {
        PaneNode::Leaf(PaneEntry {
            window_id,
            tab_id,
            pane_id,
            agent_metadata: None,
            title: String::new(),
            size,
            working_dir: None,
            is_active_pane: false,
            is_zoomed_pane: false,
            workspace: String::new(),
            cursor_pos: Default::default(),
            physical_top: 0,
            top_row: 0,
            left_col: 0,
            tty_name: None,
        })
    }

    fn split(left: PaneNode, right: PaneNode, node: SplitDirectionAndSize) -> PaneNode {
        PaneNode::Split {
            left: Box::new(left),
            right: Box::new(right),
            node,
        }
    }

    fn panes_response(tabs: Vec<PaneNode>) -> ListPanesResponse {
        ListPanesResponse {
            tabs,
            tab_titles: vec![],
            effective_tab_titles: vec![],
            tab_badges: vec![],
            agents: vec![],
            tab_rss_bytes: HashMap::new(),
            parked_tab_ids: vec![],
            window_titles: HashMap::new(),
            client_window_view_state: HashMap::new(),
        }
    }

    #[test]
    fn test_frame() {
        let mut encoded = Vec::new();
        encode_raw(0x81, 0x42, b"hello", false, &mut encoded).unwrap();
        assert_eq!(&encoded, b"\x08\x42\x81\x01hello");
        let decoded = decode_raw(encoded.as_slice()).unwrap();
        assert_eq!(decoded.ident, 0x81);
        assert_eq!(decoded.serial, 0x42);
        assert_eq!(decoded.data, b"hello");
    }

    #[test]
    fn test_frame_lengths() {
        let mut serial = 1;
        for target_len in &[128, 247, 256, 65536, 16777216] {
            let mut payload = Vec::with_capacity(*target_len);
            payload.resize(*target_len, b'a');
            let mut encoded = Vec::new();
            encode_raw(0x42, serial, payload.as_slice(), false, &mut encoded).unwrap();
            let decoded = decode_raw(encoded.as_slice()).unwrap();
            assert_eq!(decoded.ident, 0x42);
            assert_eq!(decoded.serial, serial);
            assert_eq!(decoded.data, payload);
            serial += 1;
        }
    }

    #[test]
    fn resolve_spawn_context_prefers_tab_root_size_for_pane_matches() {
        let left = TerminalSize {
            rows: 40,
            cols: 50,
            pixel_width: 500,
            pixel_height: 800,
            dpi: 96,
        };
        let right = TerminalSize {
            rows: 40,
            cols: 69,
            pixel_width: 690,
            pixel_height: 800,
            dpi: 96,
        };
        let root = TerminalSize {
            rows: 40,
            cols: 120,
            pixel_width: 1200,
            pixel_height: 800,
            dpi: 96,
        };
        let panes = panes_response(vec![split(
            leaf(7, 11, 13, left),
            leaf(7, 11, 17, right),
            SplitDirectionAndSize {
                direction: SplitDirection::Horizontal,
                first: left,
                second: right,
            },
        )]);

        assert_eq!(
            panes.resolve_spawn_context(Some(13), None),
            (Some(7), Some(root))
        );
    }

    #[test]
    fn resolve_spawn_context_falls_back_to_window_matches() {
        let size = TerminalSize {
            rows: 48,
            cols: 160,
            pixel_width: 1600,
            pixel_height: 960,
            dpi: 96,
        };
        let panes = panes_response(vec![leaf(9, 21, 34, size)]);

        assert_eq!(
            panes.resolve_spawn_context(None, Some(9)),
            (Some(9), Some(size))
        );
    }

    #[test]
    fn resolve_spawn_context_returns_none_for_unknown_targets() {
        let size = TerminalSize {
            rows: 24,
            cols: 80,
            pixel_width: 640,
            pixel_height: 384,
            dpi: 96,
        };
        let panes = panes_response(vec![leaf(3, 5, 8, size)]);

        assert_eq!(
            panes.resolve_spawn_context(Some(99), Some(42)),
            (None, None)
        );
    }

    /// Verify that PDUs with length exceeding MAX_PDU_SIZE are rejected
    /// before allocation. This prevents OOM from corrupted/malicious frames.
    #[test]
    fn reject_oversized_pdu() {
        // Craft a frame header with a length field claiming 128 MiB of data.
        // The decode should reject it before allocating.
        let mut frame = Vec::new();
        let fake_data_len: u64 = 128 * 1024 * 1024; // 128 MiB > MAX_PDU_SIZE (64 MiB)
        let serial: u64 = 1;
        let ident: u64 = 1;
        let total_len =
            fake_data_len + encoded_length(serial) as u64 + encoded_length(ident) as u64;
        leb128::write::unsigned(&mut frame, total_len).unwrap();
        leb128::write::unsigned(&mut frame, serial).unwrap();
        leb128::write::unsigned(&mut frame, ident).unwrap();
        // Don't write actual data — the decode should reject before reading it.

        let result = decode_raw(frame.as_slice());
        assert!(
            result.is_err(),
            "should reject PDU with data_len {} > MAX_PDU_SIZE {}",
            fake_data_len,
            MAX_PDU_SIZE
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("MAX_PDU_SIZE"),
            "error should mention MAX_PDU_SIZE, got: {}",
            err
        );
    }

    /// Verify that legitimate large PDUs (under the limit) still work.
    #[test]
    fn accept_large_but_valid_pdu() {
        // 1 MiB payload — well under MAX_PDU_SIZE
        let payload = vec![b'x'; 1024 * 1024];
        let mut encoded = Vec::new();
        encode_raw(0x42, 1, &payload, false, &mut encoded).unwrap();
        let decoded = decode_raw(encoded.as_slice()).unwrap();
        assert_eq!(decoded.data.len(), payload.len());
    }

    #[test]
    fn test_pdu_ping() {
        let mut encoded = Vec::new();
        Pdu::Ping(Ping {}).encode(&mut encoded, 0x40).unwrap();
        assert_eq!(&encoded, &[2, 0x40, 1]);
        assert_eq!(
            DecodedPdu {
                serial: 0x40,
                pdu: Pdu::Ping(Ping {})
            },
            Pdu::decode(encoded.as_slice()).unwrap()
        );
    }

    #[test]
    fn tab_order_pdus_round_trip() {
        for pdu in [
            Pdu::SetTabOrder(SetTabOrder {
                window_id: 7,
                tab_ids: vec![3, 2, 1],
            }),
            Pdu::TabOrderChanged(TabOrderChanged {
                window_id: 7,
                tab_ids: vec![3, 2, 1],
            }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn parked_tab_pdus_round_trip() {
        for pdu in [
            Pdu::SetParkedTabs(SetParkedTabs {
                window_id: 7,
                tab_ids: vec![1, 2, 3],
                parked_tab_ids: vec![2, 3],
            }),
            Pdu::ParkedTabsChanged(ParkedTabsChanged {
                window_id: 7,
                tab_ids: vec![1, 2, 3],
                parked_tab_ids: vec![2, 3],
            }),
            Pdu::AcknowledgeAgentAttention(AcknowledgeAgentAttention { pane_id: 9 }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn agent_metadata_change_pdus_round_trip() {
        let metadata = AgentMetadata {
            agent_id: "agent-claude".to_string(),
            name: "wakterm_claude".to_string(),
            launch_cmd: "claude".to_string(),
            declared_cwd: "/code/wakterm".to_string(),
            adopted_pid: None,
            adopted_start_time: None,
            created_at: "2026-08-21T00:00:00Z".parse().unwrap(),
            repo_root: Some("/code/wakterm".to_string()),
            worktree: None,
            branch: Some("main".to_string()),
            managed_checkout: false,
            launch_supervisor: None,
            codex_app_server: None,
        };

        for pdu in [
            Pdu::AgentMetadataChanged(AgentMetadataChanged {
                pane_id: 9,
                metadata: Some(metadata),
            }),
            Pdu::AgentMetadataChanged(AgentMetadataChanged {
                pane_id: 9,
                metadata: None,
            }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn agent_reminder_pdus_round_trip() {
        let reminder =
            |every_seconds, last_error: Option<&str>| mux::agent_reminder::AgentReminder {
                id: "reminder-1".to_string(),
                agent_id: "agent-1".to_string(),
                message: "check the build".to_string(),
                due_at: chrono::DateTime::from_timestamp(1_791_000_000, 0).unwrap(),
                every_seconds,
                created_at: chrono::DateTime::from_timestamp(1_790_999_000, 0).unwrap(),
                last_error: last_error.map(str::to_string),
            };
        for pdu in [
            Pdu::CreateAgentReminder(CreateAgentReminder {
                reminder: reminder(None, None),
            }),
            Pdu::AgentReminderResponse(AgentReminderResponse {
                reminder: reminder(Some(600), Some("the agent is not running")),
            }),
            Pdu::ListAgentReminders(ListAgentReminders {}),
            Pdu::ListAgentRemindersResponse(ListAgentRemindersResponse {
                reminders: vec![reminder(None, None), reminder(Some(60), None)],
            }),
            Pdu::ListAgentRemindersResponse(ListAgentRemindersResponse { reminders: vec![] }),
            Pdu::CancelAgentReminder(CancelAgentReminder {
                id: "reminder-1".to_string(),
            }),
            Pdu::CancelAgentReminderResponse(CancelAgentReminderResponse { cancelled: true }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn prepare_agent_input_box_round_trips() {
        for pdu in [
            Pdu::PrepareAgentInputBox(PrepareAgentInputBox { pane_id: 7 }),
            Pdu::PrepareAgentInputBoxResponse(PrepareAgentInputBoxResponse {
                blocked: None,
                draft_stashed: false,
            }),
            Pdu::PrepareAgentInputBoxResponse(PrepareAgentInputBoxResponse {
                blocked: Some("the input box holds text the user is typing".to_string()),
                draft_stashed: true,
            }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn send_queued_now_round_trips() {
        for pdu in [
            Pdu::SendQueuedNow(SendQueuedNow {
                pane_id: 7,
                input_sha256: "c84eba96".to_string(),
            }),
            Pdu::SendQueuedNowResponse(SendQueuedNowResponse { not_pressed: None }),
            Pdu::SendQueuedNowResponse(SendQueuedNowResponse {
                not_pressed: Some("Claude is not running a turn".to_string()),
            }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn submit_typed_input_response_round_trips() {
        for taken_back in [None, Some("agy started a turn".to_string())] {
            let pdu = Pdu::SubmitTypedInputResponse(SubmitTypedInputResponse { taken_back });
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn submit_typed_input_round_trips() {
        let pdu = Pdu::SubmitTypedInput(SubmitTypedInput { pane_id: 7 });
        let mut encoded = Vec::new();
        pdu.encode(&mut encoded, 42).unwrap();
        assert_eq!(
            Pdu::decode(encoded.as_slice()).unwrap(),
            DecodedPdu { serial: 42, pdu }
        );
    }

    #[test]
    fn agent_output_pdus_round_trip() {
        for pdu in [
            Pdu::ReadAgentOutput(ReadAgentOutput {
                agent_id: "agent-1".to_string(),
                cursor: Some("opaque-cursor".to_string()),
                limit: 25,
            }),
            Pdu::ReadAgentOutputResponse(ReadAgentOutputResponse {
                page: AgentOutputPage {
                    schema: mux::agent_service::AGENT_OUTPUT_SCHEMA.to_string(),
                    status: mux::agent_service::AgentOutputStatus::Ok,
                    agent_id: "agent-1".to_string(),
                    session_id: Some("opaque-session".to_string()),
                    baseline: false,
                    events: vec![mux::agent_service::AgentOutputEvent {
                        event_id: "event-1".to_string(),
                        kind: mux::agent_service::AgentOutputEventKind::AssistantMessage,
                        turn_id: Some("turn-1".to_string()),
                        timestamp: None,
                        text: "done".to_string(),
                    }],
                    next_cursor: Some("next-cursor".to_string()),
                    has_more: false,
                    detail: None,
                },
            }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn agent_api_pdus_round_trip() {
        use mux::agent_approval::{
            AgentApprovalAnswer, AgentApprovalChoice, AgentApprovalQuestion, AgentApprovalRequest,
        };
        let approval = |questions: Vec<AgentApprovalQuestion>| AgentApprovalRequest {
            schema: mux::agent_approval::AGENT_APPROVAL_SCHEMA.to_string(),
            kind: "user_question_form".to_string(),
            request_id: "approval-1".to_string(),
            agent_id: "agent-1".to_string(),
            incarnation_id: "incarnation-1".to_string(),
            turn_id: "turn-3".to_string(),
            item_id: "toolu_1".to_string(),
            observed_at: "2026-09-29T21:00:02Z".parse().unwrap(),
            prompt: Some("1. Which?".to_string()),
            reason: None,
            command: None,
            cwd: None,
            choices: vec![],
            questions,
        };
        let question = AgentApprovalQuestion {
            index: 0,
            header: Some("Browser".to_string()),
            question: "Which?".to_string(),
            multi_select: true,
            options: vec![AgentApprovalChoice {
                id: "option_1".to_string(),
                label: "Firefox".to_string(),
                description: Some("headless".to_string()),
            }],
        };
        let approval_event = |sequence: u64, approval| mux::agent_event::AgentEvent {
            sequence,
            event_id: format!("event-{sequence}"),
            kind: mux::agent_event::AgentEventKind::ApprovalRequested,
            agent_id: "agent-1".to_string(),
            incarnation_id: "incarnation-1".to_string(),
            observed_at: "2026-09-29T21:00:02Z".parse().unwrap(),
            turn_id: Some("turn-3".to_string()),
            lifecycle: None,
            reason: None,
            turn_state: None,
            text: None,
            outcome: None,
            recoverable: None,
            detail: None,
            approval: Some(approval),
            input_sha256: None,
            request_id: None,
            input_role: None,
        };
        let resolution = |answers| AgentApprovalResolutionRequest {
            request_id: "approval-1".to_string(),
            agent_id: "agent-1".to_string(),
            incarnation_id: "incarnation-1".to_string(),
            choice_id: "submit".to_string(),
            answers,
        };
        let request = mux::agent_admission::AgentPromptAdmissionRequest {
            request_id: "request-1".to_string(),
            agent_id: "agent-1".to_string(),
            incarnation_id: "incarnation-1".to_string(),
            prompt: "work".to_string(),
            paste: true,
            return_final: false,
            timeout_ms: 0,
        };
        for pdu in [
            Pdu::GetAgentApiCapabilities(GetAgentApiCapabilities {}),
            Pdu::GetAgentApiCapabilitiesResponse(GetAgentApiCapabilitiesResponse {
                capabilities: mux::agent_admission::AgentApiCapabilities::current(),
            }),
            Pdu::ListAgentApiCatalog(ListAgentApiCatalog {}),
            Pdu::AdmitAgentPrompt(AdmitAgentPrompt {
                request: request.clone(),
            }),
            Pdu::AdmitAgentPromptResponse(AdmitAgentPromptResponse {
                receipt: mux::agent_admission::AgentAdmissionReceipt::rejected(
                    &request,
                    mux::agent_admission::AgentAdmissionStatus::Busy,
                    "busy",
                ),
            }),
            Pdu::ReadAgentEvents(ReadAgentEvents {
                after_sequence: 12,
                limit: 50,
                wait_ms: 0,
            }),
            Pdu::ReadAgentEventsResponse(ReadAgentEventsResponse {
                page: mux::agent_event::AgentEventPage {
                    schema: mux::agent_event::AGENT_EVENT_SCHEMA.to_string(),
                    status: mux::agent_event::AgentEventStatus::Ok,
                    requested_after_sequence: 12,
                    oldest_available_sequence: 1,
                    latest_sequence: 12,
                    next_after_sequence: Some(12),
                    events: vec![
                        mux::agent_event::AgentEvent {
                            sequence: 12,
                            event_id: "event-12".to_string(),
                            kind: mux::agent_event::AgentEventKind::TurnFinal,
                            agent_id: "agent-1".to_string(),
                            incarnation_id: "incarnation-1".to_string(),
                            observed_at: "2026-09-29T21:00:00Z".parse().unwrap(),
                            turn_id: Some("turn-1".to_string()),
                            lifecycle: None,
                            reason: None,
                            turn_state: Some("waiting_on_user".to_string()),
                            text: Some("done".to_string()),
                            outcome: Some("completed".to_string()),
                            recoverable: None,
                            detail: None,
                            approval: None,
                            input_sha256: None,
                            request_id: None,
                            input_role: None,
                        },
                        mux::agent_event::AgentEvent {
                            sequence: 13,
                            event_id: "event-13".to_string(),
                            kind: mux::agent_event::AgentEventKind::TurnStarted,
                            agent_id: "agent-1".to_string(),
                            incarnation_id: "incarnation-1".to_string(),
                            observed_at: "2026-09-29T21:00:01Z".parse().unwrap(),
                            turn_id: Some("turn-2".to_string()),
                            lifecycle: None,
                            reason: None,
                            turn_state: None,
                            text: None,
                            outcome: None,
                            recoverable: None,
                            detail: None,
                            approval: None,
                            input_sha256: Some("abc123".to_string()),
                            request_id: Some("request-1".to_string()),
                            input_role: Some(mux::agent_event::AgentInputRole::Steer),
                        },
                        approval_event(14, approval(vec![question.clone()])),
                        approval_event(15, approval(vec![])),
                        mux::agent_event::AgentEvent {
                            sequence: 16,
                            event_id: "event-16".to_string(),
                            kind: mux::agent_event::AgentEventKind::InputAccepted,
                            agent_id: "agent-1".to_string(),
                            incarnation_id: "incarnation-1".to_string(),
                            observed_at: "2026-09-29T21:00:03Z".parse().unwrap(),
                            turn_id: Some("turn-2".to_string()),
                            lifecycle: None,
                            reason: Some("queued".to_string()),
                            turn_state: None,
                            text: None,
                            outcome: None,
                            recoverable: None,
                            detail: None,
                            approval: None,
                            input_sha256: Some("def456".to_string()),
                            request_id: None,
                            input_role: Some(mux::agent_event::AgentInputRole::Queued),
                        },
                    ],
                    recovery: None,
                },
            }),
            Pdu::ResolveAgentApproval(ResolveAgentApproval {
                resolution: resolution(vec![]),
            }),
            Pdu::ResolveAgentApproval(ResolveAgentApproval {
                resolution: resolution(vec![
                    AgentApprovalAnswer {
                        question: 0,
                        choices: vec!["option_1".to_string()],
                        text: None,
                    },
                    AgentApprovalAnswer {
                        question: 1,
                        choices: vec![],
                        text: Some("ten days".to_string()),
                    },
                ]),
            }),
            Pdu::GetPaneStatus(GetPaneStatus {}),
            Pdu::GetPaneStatusResponse(GetPaneStatusResponse {
                sampled_at_ms: 1_777_000_000_000,
                agents: vec![],
                tab_rss_bytes: HashMap::from([(7, 42_000_000)]),
                codex_process_memory: Some(mux::codex_process_memory::CodexProcessMemory {
                    sampled_at_ms: 1_777_000_000_000,
                    process_count: 50,
                    pss_bytes: Some(800_000_000),
                }),
            }),
            Pdu::PromoteCodexAppServer(PromoteCodexAppServer {
                pane_id: 9,
                thread_id: "01a02767-c120-77b2-88a1-4e17c93a7549".to_string(),
            }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 43).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 43, pdu }
            );
        }
    }

    #[test]
    fn list_agents_response_round_trips_mixed_transports() {
        fn snapshot(
            name: &str,
            codex_app_server: Option<mux::agent::CodexAppServerSession>,
        ) -> AgentSnapshot {
            let metadata = AgentMetadata {
                agent_id: format!("agent-{name}"),
                name: name.to_string(),
                launch_cmd: "codex".to_string(),
                declared_cwd: format!("file:///tmp/{name}"),
                adopted_pid: None,
                adopted_start_time: None,
                created_at: "2026-08-18T00:00:00Z".parse().unwrap(),
                repo_root: None,
                worktree: None,
                branch: None,
                managed_checkout: false,
                launch_supervisor: None,
                codex_app_server,
            };
            AgentSnapshot {
                runtime: mux::agent::AgentRuntimeSnapshot::new(&metadata),
                metadata,
                pane_id: 1,
                tab_id: 2,
                window_id: 3,
                workspace: "default".to_string(),
                domain_id: 4,
                origin: mux::agent::AgentOrigin::Adopted,
                detection_source: None,
                needs_attention: false,
            }
        }

        let pdu = Pdu::ListAgentsResponse(ListAgentsResponse {
            agents: vec![
                snapshot("observed", None),
                snapshot(
                    "managed",
                    Some(mux::agent::CodexAppServerSession {
                        thread_id: "thread-1".to_string(),
                        session_id: "session-1".to_string(),
                        executable: "codex".to_string(),
                        version: "codex-cli 1.0".to_string(),
                        tui_args: vec![],
                    }),
                ),
            ],
        });
        let mut encoded = Vec::new();
        pdu.encode(&mut encoded, 44).unwrap();
        assert_eq!(
            Pdu::decode(encoded.as_slice()).unwrap(),
            DecodedPdu { serial: 44, pdu }
        );
    }

    #[test]
    fn stream_decode() {
        let mut encoded = Vec::new();
        Pdu::Ping(Ping {}).encode(&mut encoded, 0x1).unwrap();
        Pdu::Pong(Pong {}).encode(&mut encoded, 0x2).unwrap();
        assert_eq!(encoded.len(), 6);

        let mut cursor = Cursor::new(encoded.as_slice());
        let mut read_buffer = Vec::new();

        assert_eq!(
            Pdu::try_read_and_decode(&mut cursor, &mut read_buffer).unwrap(),
            Some(DecodedPdu {
                serial: 1,
                pdu: Pdu::Ping(Ping {})
            })
        );
        assert_eq!(
            Pdu::try_read_and_decode(&mut cursor, &mut read_buffer).unwrap(),
            Some(DecodedPdu {
                serial: 2,
                pdu: Pdu::Pong(Pong {})
            })
        );
        let err = Pdu::try_read_and_decode(&mut cursor, &mut read_buffer).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn test_pdu_ping_base91() {
        let mut encoded = Vec::new();
        {
            let mut encoder = base91::Base91Encoder::new(&mut encoded);
            Pdu::Ping(Ping {}).encode(&mut encoder, 0x41).unwrap();
        }
        assert_eq!(&encoded, &[60, 67, 75, 65]);
        let decoded = base91::decode(&encoded);
        assert_eq!(
            DecodedPdu {
                serial: 0x41,
                pdu: Pdu::Ping(Ping {})
            },
            Pdu::decode(decoded.as_slice()).unwrap()
        );
    }

    #[test]
    fn test_pdu_pong() {
        let mut encoded = Vec::new();
        Pdu::Pong(Pong {}).encode(&mut encoded, 0x42).unwrap();
        assert_eq!(&encoded, &[2, 0x42, 2]);
        assert_eq!(
            DecodedPdu {
                serial: 0x42,
                pdu: Pdu::Pong(Pong {})
            },
            Pdu::decode(encoded.as_slice()).unwrap()
        );
    }

    #[test]
    fn tab_title_changed_accepts_legacy_payload_without_badge() {
        let legacy = LegacyTabTitleChanged {
            tab_id: 7,
            title: "wezterm".to_string(),
        };
        let (data, is_compressed) = serialize(&legacy).unwrap();
        let decoded: TabTitleChanged = deserialize(data.as_slice(), is_compressed).unwrap();

        assert_eq!(
            decoded,
            TabTitleChanged {
                tab_id: 7,
                title: "wezterm".to_string(),
                badge: AgentTabBadgeState::default(),
            }
        );
    }

    #[test]
    fn tab_title_changed_legacy_decoder_ignores_badge() {
        let current = TabTitleChanged {
            tab_id: 7,
            title: "wezterm".to_string(),
            badge: AgentTabBadgeState {
                waiting_on_user: true,
                needs_attention: true,
            },
        };
        let (data, is_compressed) = serialize(&current).unwrap();
        let decoded: LegacyTabTitleChanged = deserialize(data.as_slice(), is_compressed).unwrap();

        assert_eq!(
            decoded,
            LegacyTabTitleChanged {
                tab_id: 7,
                title: "wezterm".to_string(),
            }
        );
    }

    #[derive(Deserialize, Serialize, PartialEq, Debug)]
    struct LegacySetClientId {
        client_id: ClientId,
        view_id: ClientViewId,
        is_proxy: bool,
    }

    fn test_client_id() -> ClientId {
        ClientId {
            hostname: "example-host".to_string(),
            username: "example-user".to_string(),
            pid: 1234,
            epoch: 5678,
            id: 9,
            ssh_auth_sock: Some("/tmp/ssh-auth.sock".to_string()),
        }
    }

    #[test]
    fn set_client_id_accepts_legacy_payload_without_client_version() {
        let legacy = LegacySetClientId {
            client_id: test_client_id(),
            view_id: ClientViewId("client-view".to_string()),
            is_proxy: false,
        };
        let (data, is_compressed) = serialize(&legacy).unwrap();
        let decoded: SetClientId = deserialize(data.as_slice(), is_compressed).unwrap();

        assert_eq!(
            decoded,
            SetClientId {
                client_id: test_client_id(),
                view_id: ClientViewId("client-view".to_string()),
                is_proxy: false,
                client_version_string: None,
                shows_tabs: false,
            }
        );
    }

    #[test]
    fn set_client_id_legacy_decoder_ignores_client_version() {
        let current = SetClientId {
            client_id: test_client_id(),
            view_id: ClientViewId("client-view".to_string()),
            is_proxy: false,
            client_version_string: Some("wakterm 20260320".to_string()),
            shows_tabs: true,
        };
        let (data, is_compressed) = serialize(&current).unwrap();
        let decoded: LegacySetClientId = deserialize(data.as_slice(), is_compressed).unwrap();

        assert_eq!(
            decoded,
            LegacySetClientId {
                client_id: test_client_id(),
                view_id: ClientViewId("client-view".to_string()),
                is_proxy: false,
            }
        );
    }

    #[test]
    fn only_a_window_size_sent_in_use_counts_as_input() {
        let size = TerminalSize {
            rows: 40,
            cols: 120,
            pixel_width: 960,
            pixel_height: 720,
            dpi: 96,
        };
        let report = |in_use| {
            Pdu::SetWindowSize(SetWindowSize {
                window_id: 3,
                size,
                in_use,
            })
        };
        assert!(report(true).is_user_input());
        assert!(!report(false).is_user_input());
    }

    #[test]
    fn set_client_id_and_sizing_round_trip() {
        let size = TerminalSize {
            rows: 66,
            cols: 235,
            pixel_width: 2350,
            pixel_height: 1320,
            dpi: 96,
        };
        for pdu in [
            Pdu::SetClientId(SetClientId {
                client_id: test_client_id(),
                view_id: ClientViewId("client-view".to_string()),
                is_proxy: false,
                client_version_string: Some("wakterm 20261202".to_string()),
                shows_tabs: true,
            }),
            Pdu::SetWindowSize(SetWindowSize {
                window_id: 3,
                size,
                in_use: false,
            }),
            Pdu::SetWindowSize(SetWindowSize {
                window_id: 3,
                size,
                in_use: true,
            }),
            Pdu::TabResized(TabResized {
                tab_id: 5,
                size: None,
            }),
            Pdu::TabResized(TabResized {
                tab_id: 5,
                size: Some(size),
            }),
        ] {
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 42).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 42, pdu }
            );
        }
    }

    #[test]
    fn get_pane_render_changes_response_round_trips_alt_screen_active() {
        for alt_screen_active in [false, true] {
            let pdu = Pdu::GetPaneRenderChangesResponse(GetPaneRenderChangesResponse {
                pane_id: 7,
                mouse_grabbed: false,
                alt_screen_active,
                cursor_position: StableCursorPosition::default(),
                dimensions: RenderableDimensions {
                    cols: 80,
                    viewport_rows: 24,
                    scrollback_rows: 24,
                    physical_top: 0,
                    scrollback_top: 0,
                    dpi: 96,
                    pixel_width: 800,
                    pixel_height: 480,
                    reverse_video: false,
                },
                dirty_lines: vec![],
                title: "wakterm".to_string(),
                working_dir: None,
                bonus_lines: Vec::new().into(),
                input_serial: None,
                seqno: 1,
            });
            let mut encoded = Vec::new();
            pdu.encode(&mut encoded, 45).unwrap();
            assert_eq!(
                Pdu::decode(encoded.as_slice()).unwrap(),
                DecodedPdu { serial: 45, pdu }
            );
        }
    }

    #[test]
    fn test_bogus_pdu() {
        let mut encoded = Vec::new();
        encode_raw(0xdeadbeef, 0x42, b"hello", false, &mut encoded).unwrap();
        assert_eq!(
            DecodedPdu {
                serial: 0x42,
                pdu: Pdu::Invalid { ident: 0xdeadbeef }
            },
            Pdu::decode(encoded.as_slice()).unwrap()
        );
    }
}
