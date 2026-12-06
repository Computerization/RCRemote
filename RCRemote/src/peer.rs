//! Version announcements for session peers and relay nodes.

use crate::proto::{Reader, Writer};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerInfo {
    pub version: Option<String>,
    pub protocol: u16,
}

impl PeerInfo {
    pub fn new(version: String, protocol: u16) -> Self {
        let version = (!version.is_empty()
            && version.len() <= 32
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b)))
        .then_some(version);
        Self { version, protocol }
    }

    pub fn local(protocol: u16) -> Self {
        Self::new(crate::VERSION_STR.into(), protocol)
    }

    pub fn compatible_with(&self, protocol: u16) -> bool {
        self.protocol == protocol
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer
            .u16(self.protocol)
            .str(self.version.as_deref().unwrap_or(""));
        writer.finish()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut reader = Reader::new(bytes);
        let protocol = reader.u16()?;
        let version = reader.str()?;
        if protocol == 0 || reader.remaining() != 0 {
            return Err("版本宣称格式无效".into());
        }
        Ok(Self::new(version, protocol))
    }
}
