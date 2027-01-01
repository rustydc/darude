//! Provider-side helpers for typed, durable sub-objects. The broker owns
//! delegation and revocation. The provider owns the exact object and rights
//! it issued, which cannot be inferred from a later restore session.
use capnp::{
    capability::{FromClientHook, Promise, Server},
    private::capability::ClientHook,
    Error,
};
use capnp_rpc::pry;
use darude_wire::restorable_capnp::{recreatable, restorable};
use hmac::{Hmac, Mac};
use serde::{de::DeserializeOwned, Serialize};
use std::{fs, io::Write, path::Path};

pub type Hook = Box<dyn ClientHook>;
type Signer = Hmac<sha2::Sha256>;

#[derive(Clone)]
pub struct Keys([u8; 32]);

impl Keys {
    /// One secret per grain, stored alongside its private state. No per-object
    /// table or writes for the common case of short-lived, unsaved objects.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(".object-key");
        if !path.try_exists()? {
            let mut f = fs::File::create_new(&path)?;
            f.write_all(&rand::random::<[u8; 32]>())?;
            f.sync_all()?;
        }
        Ok(Self(fs::read(path)?.try_into().map_err(|_| anyhow::anyhow!("Invalid object key"))?))
    }

    fn sign(&self, scope: &impl Serialize) -> capnp::Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(scope).map_err(|e| Error::failed(e.to_string()))?;
        let mut mac = Signer::new_from_slice(&self.0).unwrap();
        mac.update(&bytes);
        bytes.extend_from_slice(&mac.finalize().into_bytes());
        Ok(bytes)
    }

    fn verify<T: DeserializeOwned>(&self, bytes: &[u8]) -> capnp::Result<T> {
        let bad = || Error::failed("Invalid object key".into());
        let (data, tag) = bytes.split_at(bytes.len().checked_sub(32).ok_or_else(bad)?);
        let mut mac = Signer::new_from_slice(&self.0).unwrap();
        mac.update(data);
        mac.verify_slice(tag).map_err(|_| bad())?;
        serde_json::from_slice(data).map_err(|_| bad())
    }

    pub fn key(&self, scope: &impl Serialize, name: &'static str) -> capnp::Result<Key> {
        Ok(Key { bytes: self.sign(scope)?, name })
    }

    pub fn restorer<T: DeserializeOwned>(
        &self,
        resolve: impl Fn(T) -> capnp::Result<Hook> + 'static,
    ) -> Hook {
        let keys = self.clone();
        let client: restorable::Client =
            capnp_rpc::new_client(Restorer(move |bytes: &[u8]| resolve(keys.verify(bytes)?)));
        client.into_client_hook()
    }
}

pub struct Key {
    bytes: Vec<u8>,
    name: &'static str,
}

impl Key {
    pub fn wrap(self, primary: impl Server + 'static) -> Hook {
        let client: recreatable::Client = crate::multiface::client_with_recreatable(primary, self);
        client.into_client_hook()
    }
}
impl recreatable::Server for Key {
    fn key(
        &mut self,
        _: recreatable::KeyParams,
        mut out: recreatable::KeyResults,
    ) -> Promise<(), Error> {
        out.get().set_object_id(&self.bytes);
        out.get().set_name(self.name);
        Promise::ok(())
    }
}
struct Restorer<F>(F);
impl<F: Fn(&[u8]) -> capnp::Result<Hook>> restorable::Server for Restorer<F> {
    fn restore(
        &mut self,
        p: restorable::RestoreParams,
        mut out: restorable::RestoreResults,
    ) -> Promise<(), Error> {
        let cap = pry!((self.0)(pry!(pry!(p.get()).get_object_id())));
        out.get().get_cap().set_as_capability(cap);
        Promise::ok(())
    }
}

/// Return a typed capability with inline schema for dynamic consumers.
#[macro_export]
macro_rules! vend_object {
    ($out:ident, $client:ty, $hook:expr, $schema:expr) => {{
        let hook = capnp_rpc::pry!($hook);
        let mut result = $out.get();
        result.set_cap(<$client as capnp::capability::FromClientHook>::new(hook));
        result.set_interface_id(<$client as capnp::traits::HasTypeId>::TYPE_ID);
        result.set_schema($schema);
        capnp::capability::Promise::ok(())
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_keys_survive_restart_and_reject_changes() {
        let dir = std::env::temp_dir().join(format!("keys-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        let mut bytes = Keys::open(&dir).unwrap().sign(&"reader").unwrap();
        let keys = Keys::open(&dir).unwrap();
        assert_eq!(keys.verify::<String>(&bytes).unwrap(), "reader");
        assert!(Keys([0; 32]).verify::<String>(&bytes).is_err());
        bytes[1] ^= 1;
        assert!(keys.verify::<String>(&bytes).is_err());
        assert!(keys.verify::<String>(&bytes[..8]).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
