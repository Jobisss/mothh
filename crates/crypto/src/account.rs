//! Criptografia das conversas pela chave da conta (desde 15/12/2026).
//!
//! O modelo antigo (MLS, um membro por aparelho) obrigava cada aparelho a
//! entrar em cada grupo e só lia o que chegasse depois disso. Este é mais
//! simples e funciona de qualquer aparelho em que a pessoa entre:
//!
//! - **Chave da conta** (32 bytes aleatórios): fica no servidor trancada por
//!   uma chave derivada da senha (Argon2id + sal). Quem entra com a senha
//!   destranca; o aparelho guarda uma cópia no cofre do sistema para entrar
//!   depois pelo token, sem senha.
//! - **Par X25519 da conta**: a parte pública fica aberta no servidor; a
//!   secreta vai trancada pela chave da conta. Serve para outra pessoa
//!   entregar a chave de uma conversa sem saber a sua senha.
//! - **Chave da conversa** (32 bytes): uma por conversa, igual para todos os
//!   membros, entregue a cada um trancada para o par X25519 dele
//!   ([`seal_to`]). Cifra o texto ([`seal_text`]) e dá a chave da mídia da
//!   chamada ([`media_key`]).
//!
//! O banco do servidor só tem bytes cifrados. Mas a senha passa pelo
//! servidor no login, então quem controla o servidor conseguiria, se
//! quisesse, derivar a chave: é a troca que o mothh fez por poder ler tudo de
//! qualquer aparelho (ver `docs/seguranca.md`).

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use openmls_rust_crypto::RustCrypto;
use openmls_traits::random::OpenMlsRand;
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::Error;

pub const KEY_LEN: usize = 32;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 24;

/// Começo do texto cifrado do modelo novo. Uma mensagem do MLS começa com a
/// versão do protocolo (0x00 0x01), então as duas nunca se confundem.
const TEXT_MAGIC: &[u8; 4] = b"mth2";

pub type Key = [u8; KEY_LEN];

fn random<const N: usize>() -> Result<[u8; N], Error> {
    RustCrypto::default()
        .random_array::<N>()
        .map_err(Error::mls)
}

/// Uma chave nova (da conta ou de uma conversa).
pub fn new_key() -> Result<Key, Error> {
    random::<KEY_LEN>()
}

/// O que fica no servidor sobre a conta: tudo menos a chave da conta aberta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountBundle {
    /// Sal do Argon2 da senha.
    pub salt: Vec<u8>,
    /// A chave da conta, trancada pela senha.
    pub wrapped: Vec<u8>,
    /// A parte pública do par X25519.
    pub public: Vec<u8>,
    /// A parte secreta do par, trancada pela chave da conta.
    pub secret: Vec<u8>,
}

/// A conta destrancada neste aparelho.
#[derive(Clone)]
pub struct Account {
    key: Key,
    secret: StaticSecret,
}

impl std::fmt::Debug for Account {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Account(..)")
    }
}

/// A chave que tranca a chave da conta, derivada da senha. Lenta de
/// propósito (Argon2id, 19 MiB).
fn password_key(password: &str, salt: &[u8]) -> Result<Key, Error> {
    let params = Params::new(19 * 1024, 2, 1, Some(KEY_LEN)).map_err(Error::mls)?;
    let mut out = [0u8; KEY_LEN];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut out)
        .map_err(Error::mls)?;
    Ok(out)
}

fn seal(key: &Key, aad: &[u8], plain: &[u8]) -> Result<Vec<u8>, Error> {
    let nonce = random::<NONCE_LEN>()?;
    let sealed = XChaCha20Poly1305::new(key.into())
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad })
        .map_err(|_| Error::Corrupted)?;
    let mut out = nonce.to_vec();
    out.extend_from_slice(&sealed);
    Ok(out)
}

fn open(key: &Key, aad: &[u8], bytes: &[u8]) -> Result<Vec<u8>, Error> {
    if bytes.len() < NONCE_LEN {
        return Err(Error::Corrupted);
    }
    let (nonce, sealed) = bytes.split_at(NONCE_LEN);
    XChaCha20Poly1305::new(key.into())
        .decrypt(XNonce::from_slice(nonce), Payload { msg: sealed, aad })
        .map_err(|_| Error::Corrupted)
}

fn to_key(bytes: &[u8]) -> Result<Key, Error> {
    bytes.try_into().map_err(|_| Error::Corrupted)
}

impl Account {
    /// Uma conta nova: chave e par X25519 novos, e o que vai para o servidor.
    pub fn create(password: &str) -> Result<(Self, AccountBundle), Error> {
        let account = Self::from_key_and_secret(new_key()?, random::<KEY_LEN>()?);
        let bundle = account.bundle(password)?;
        Ok((account, bundle))
    }

    fn from_key_and_secret(key: Key, secret: [u8; KEY_LEN]) -> Self {
        Self {
            key,
            secret: StaticSecret::from(secret),
        }
    }

    /// O que vai para o servidor, trancado por `password` (com sal novo):
    /// ao criar a conta e ao trocar a senha.
    pub fn bundle(&self, password: &str) -> Result<AccountBundle, Error> {
        let salt = random::<SALT_LEN>()?.to_vec();
        let wrapped = seal(&password_key(password, &salt)?, b"mothh conta", &self.key)?;
        let secret = seal(&self.key, b"mothh par", self.secret.as_bytes())?;
        Ok(AccountBundle {
            salt,
            wrapped,
            public: self.public().to_vec(),
            secret,
        })
    }

    /// Destranca com a senha o que veio do servidor.
    pub fn unlock(password: &str, bundle: &AccountBundle) -> Result<Self, Error> {
        let key = to_key(&open(
            &password_key(password, &bundle.salt)?,
            b"mothh conta",
            &bundle.wrapped,
        )?)?;
        Self::from_saved(&key, bundle)
    }

    /// Com a chave da conta guardada no aparelho (entrada pelo token).
    pub fn from_saved(key: &Key, bundle: &AccountBundle) -> Result<Self, Error> {
        let secret = to_key(&open(key, b"mothh par", &bundle.secret)?)?;
        let account = Self::from_key_and_secret(*key, secret);
        if account.public().as_slice() != bundle.public.as_slice() {
            return Err(Error::Corrupted);
        }
        Ok(account)
    }

    /// A chave da conta, para guardar no cofre do aparelho.
    pub fn key(&self) -> &Key {
        &self.key
    }

    pub fn public(&self) -> [u8; KEY_LEN] {
        PublicKey::from(&self.secret).to_bytes()
    }

    /// Abre uma chave de conversa entregue a esta conta ([`seal_to`]).
    pub fn open_conversation_key(&self, conversation: &[u8], sealed: &[u8]) -> Result<Key, Error> {
        if sealed.len() < KEY_LEN {
            return Err(Error::Corrupted);
        }
        let (ephemeral, rest) = sealed.split_at(KEY_LEN);
        let ephemeral = PublicKey::from(to_key(ephemeral)?);
        let shared = self.secret.diffie_hellman(&ephemeral);
        let key = box_key(shared.as_bytes(), ephemeral.as_bytes(), &self.public())?;
        to_key(&open(&key, conversation, rest)?)
    }
}

fn box_key(shared: &[u8], ephemeral: &[u8], recipient: &[u8]) -> Result<Key, Error> {
    let mut info = b"mothh caixa".to_vec();
    info.extend_from_slice(ephemeral);
    info.extend_from_slice(recipient);
    let mut key = [0u8; KEY_LEN];
    Hkdf::<Sha256>::new(None, shared)
        .expand(&info, &mut key)
        .map_err(Error::mls)?;
    Ok(key)
}

/// Tranca a chave de uma conversa para a conta dona de `public` (X25519
/// efêmero + HKDF + XChaCha20-Poly1305), amarrada ao id da conversa.
pub fn seal_to(public: &[u8], conversation: &[u8], key: &Key) -> Result<Vec<u8>, Error> {
    let recipient = PublicKey::from(to_key(public)?);
    let ephemeral = StaticSecret::from(random::<KEY_LEN>()?);
    let ephemeral_public = PublicKey::from(&ephemeral);
    let shared = ephemeral.diffie_hellman(&recipient);
    let box_key = box_key(
        shared.as_bytes(),
        ephemeral_public.as_bytes(),
        recipient.as_bytes(),
    )?;
    let mut out = ephemeral_public.as_bytes().to_vec();
    out.extend_from_slice(&seal(&box_key, conversation, key)?);
    Ok(out)
}

/// O "dado associado" de um texto: conversa e autor. Mudar qualquer um dos
/// dois no servidor faz a mensagem não abrir.
fn text_aad(conversation: &[u8], author: &[u8]) -> Vec<u8> {
    let mut aad = b"mothh texto".to_vec();
    aad.extend_from_slice(conversation);
    aad.extend_from_slice(author);
    aad
}

/// Cifra o texto de uma mensagem com a chave da conversa.
pub fn seal_text(
    key: &Key,
    conversation: &[u8],
    author: &[u8],
    text: &[u8],
) -> Result<Vec<u8>, Error> {
    let mut out = TEXT_MAGIC.to_vec();
    out.extend_from_slice(&seal(key, &text_aad(conversation, author), text)?);
    Ok(out)
}

/// O texto é do modelo novo ([`seal_text`]); senão é do MLS de antes.
pub fn is_text(sealed: &[u8]) -> bool {
    sealed.starts_with(TEXT_MAGIC)
}

/// Abre um texto de [`seal_text`].
pub fn open_text(
    key: &Key,
    conversation: &[u8],
    author: &[u8],
    sealed: &[u8],
) -> Result<Vec<u8>, Error> {
    let Some(rest) = sealed.strip_prefix(TEXT_MAGIC.as_slice()) else {
        return Err(Error::Corrupted);
    };
    open(key, &text_aad(conversation, author), rest)
}

/// A chave da mídia da chamada, tirada da chave da conversa.
pub fn media_key(key: &Key, len: usize) -> Result<Vec<u8>, Error> {
    let mut out = vec![0u8; len];
    Hkdf::<Sha256>::new(None, key)
        .expand(b"mothh sframe", &mut out)
        .map_err(Error::mls)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn senha_destranca_a_conta_e_a_chave_da_conversa() {
        let (ana, bundle) = Account::create("senha boa").unwrap();
        assert!(Account::unlock("senha errada", &bundle).is_err());
        let again = Account::unlock("senha boa", &bundle).unwrap();
        assert_eq!(again.public(), ana.public());
        let saved = Account::from_saved(ana.key(), &bundle).unwrap();
        assert_eq!(saved.public(), ana.public());

        // Trocar a senha mantém a mesma conta.
        let changed = ana.bundle("senha nova").unwrap();
        assert_eq!(
            Account::unlock("senha nova", &changed).unwrap().public(),
            ana.public()
        );

        let conversation = b"conversa-1";
        let key = new_key().unwrap();
        let sealed = seal_to(&ana.public(), conversation, &key).unwrap();
        assert_eq!(
            again.open_conversation_key(conversation, &sealed).unwrap(),
            key
        );
        assert!(again.open_conversation_key(b"outra", &sealed).is_err());
        let (bia, _) = Account::create("x").unwrap();
        assert!(bia.open_conversation_key(conversation, &sealed).is_err());

        let text = seal_text(&key, conversation, b"ana", b"oi").unwrap();
        assert!(is_text(&text));
        assert_eq!(open_text(&key, conversation, b"ana", &text).unwrap(), b"oi");
        assert!(open_text(&key, conversation, b"bia", &text).is_err());
        assert_eq!(media_key(&key, 32).unwrap(), media_key(&key, 32).unwrap());
    }
}
