use crate::proto::{Reader, Writer};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{self, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};

pub type DeviceId = [u8; 32];
pub const CAPABILITY: &[u8] = b"RCRI\x01";

pub struct DeviceKey(Ed25519KeyPair, [u8; 32]);

impl DeviceKey {
    pub fn generate_seed() -> Result<[u8; 32], String> {
        let mut seed = [0; 32];
        SystemRandom::new()
            .fill(&mut seed)
            .map_err(|_| "无法生成设备密钥")?;
        Ok(seed)
    }

    pub fn from_seed(seed: &[u8]) -> Result<Self, String> {
        let pair = Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| "设备密钥格式无效")?;
        let stored: [u8; 32] = seed.try_into().map_err(|_| "设备密钥格式无效")?;
        Ok(Self(pair, stored))
    }

    /// The seed this key was derived from.
    pub fn seed(&self) -> [u8; 32] {
        self.1
    }

    pub fn public_key(&self) -> DeviceId {
        self.0.public_key().as_ref().try_into().unwrap()
    }
}

pub(super) struct IdentityProof<'a> {
    pub token_proof: &'a [u8; 32],
    pub side: &'a [u8],
    pub controller: Option<&'a DeviceId>,
}

impl IdentityProof<'_> {
    fn transcript(&self) -> Vec<u8> {
        let mut message = b"RCRemote device identity v1\0".to_vec();
        message.extend_from_slice(self.side);
        message.extend_from_slice(self.token_proof);
        if let Some(controller) = self.controller {
            message.extend_from_slice(controller);
        }
        message
    }

    pub(super) fn write(&self, out: &mut Writer, key: &DeviceKey) {
        out.bytes(&key.public_key())
            .bytes(key.0.sign(&self.transcript()).as_ref());
    }

    pub(super) fn read(&self, reader: &mut Reader<'_>) -> Result<DeviceId, String> {
        let peer: DeviceId = reader.take(32)?.try_into().unwrap();
        let signature = reader.take(64)?;
        if reader.remaining() != 0 {
            return Err("设备身份消息格式无效".into());
        }
        UnparsedPublicKey::new(&signature::ED25519, peer)
            .verify(&self.transcript(), signature)
            .map_err(|_| "无法验证对端设备身份")?;
        Ok(peer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proofs_are_bound_to_session_role_and_controller() {
        let key = DeviceKey::from_seed(&[4; 32]).unwrap();
        let other = [5; 32];
        let proof = IdentityProof {
            token_proof: &[1; 32],
            side: b"host",
            controller: Some(&other),
        };
        let mut writer = Writer::new();
        proof.write(&mut writer, &key);
        assert_eq!(
            proof.read(&mut Reader::new(&writer.buf)).unwrap(),
            key.public_key()
        );
        for altered in [
            IdentityProof {
                token_proof: &[2; 32],
                ..proof
            },
            IdentityProof {
                side: b"controller",
                ..proof
            },
            IdentityProof {
                controller: Some(&[6; 32]),
                ..proof
            },
        ] {
            assert!(altered.read(&mut Reader::new(&writer.buf)).is_err());
        }
        writer.buf[0] ^= 1;
        assert!(proof.read(&mut Reader::new(&writer.buf)).is_err());
    }
}
