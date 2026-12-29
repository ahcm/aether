pub mod codec;
pub mod ocap;
pub mod protocol;
pub mod ring;
pub mod sys;

pub use codec::{
    FRAME_HEADER_LEN, FRAME_MAGIC, FRAME_VERSION, MAX_FDS_PER_MSG, MAX_PAYLOAD_BYTES, WireError,
    decode_frame, encode_frame,
};
pub use ocap::{
    CapabilityGrant, CapabilityId, CapabilityScope, ClientQuotas, Handle, HandleTable, IdentityId,
    Token,
};
pub use protocol::{
    BrokerMsg, BufferFormatMeta, ColorMeta, ColorSpace, CompositorMsg, ControlMsg, DeliveredInput,
    ErrorCode, InputEvent, ProtectionFlags, Rect, SemanticNode, SemanticRole, Stratum, SurfaceInfo,
    Transform2D,
};
pub use ring::{
    MAX_RING_CAPACITY, MAX_RING_RECORD, MIN_RING_CAPACITY, RING_HEADER_LEN, RING_MAGIC, RingError,
    ShmRingConsumer, ShmRingProducer,
};
pub use sys::{
    Epoll, MmapMut, MmapReadOnly, PeerCred, SeqPacketListener, SeqPacketStream, ShmMemfd,
    SyncFence, UeventMonitor, UnixStreamFd, UnixStreamListener, active_vt, evdev_get_key_state,
    evdev_set_grab, install_termination_handler, random_token, send_sigterm, switch_vt,
};
