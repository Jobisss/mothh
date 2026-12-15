//! Criptografia ponta a ponta das conversas, do lado do app.
//!
//! Desde 15/12/2026 pela chave da conta (`crypto::account`): cada conversa
//! tem uma chave, entregue a cada membro trancada para a conta dele; a chave
//! da conta fica no servidor trancada pela senha. Qualquer aparelho que
//! entra com a senha abre todas as conversas e todo o histórico, e a chamada
//! tira a chave da mídia da mesma chave, sem esperar troca de chaves.
//!
//! O modelo anterior (MLS, um membro por aparelho) deixou mensagens que este
//! modelo não abre. As que este aparelho já tinha lido continuam aparecendo,
//! pela cópia guardada em `<perfil>.<conta>.textos`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crypto::account::{self, Account, AccountBundle, Key};
use crypto::{FileVault, SystemVault, Vault};
use protocol::{
    AccountKeys, ChatMessage, ClientMessage, ConversationId, ConversationKey, DeviceId,
    MAX_MESSAGE_CHARS, MessageId, Sealed, UserId,
};

use crate::session::profile_file;

/// Uma mensagem que este aparelho não abre.
pub const UNREADABLE: &str = "[cifrada: este aparelho não tem a chave desta mensagem]";
/// Mensagem do modelo antigo de criptografia que este aparelho não tinha lido.
pub const OLD: &str = "[mensagem antiga: de antes da criptografia nova, não abre mais]";
/// Esperando a chave da conversa chegar; some quando ela chegar.
pub const DECRYPTING: &str = "[decifrando...]";

/// A conta neste aparelho ainda não está aberta e precisa da senha.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NeedPassword;

fn bundle_of(keys: &AccountKeys) -> AccountBundle {
    AccountBundle {
        salt: keys.salt.0.clone(),
        wrapped: keys.wrapped.0.clone(),
        public: keys.public.0.clone(),
        secret: keys.secret.0.clone(),
    }
}

fn keys_of(bundle: AccountBundle) -> AccountKeys {
    AccountKeys {
        salt: Sealed(bundle.salt),
        wrapped: Sealed(bundle.wrapped),
        public: Sealed(bundle.public),
        secret: Sealed(bundle.secret),
    }
}

/// Onde as chaves deste aparelho ficam: o cofre do sistema, ou o arquivo
/// `cofre.json` quando não há cofre. Roda numa thread comum: o cofre do
/// sistema às vezes usa um runtime próprio por baixo.
fn with_vault<T: Send>(profile: &str, f: impl Fn(&dyn Vault) -> T + Sync) -> Option<T> {
    let file_vault = profile_file(profile, "cofre.json")?;
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                if !file_vault.exists() {
                    let system = SystemVault::new(profile);
                    // Confere se o cofre responde antes de confiar nele.
                    if system.get("teste").is_ok() {
                        return f(&system);
                    }
                    eprintln!(
                        "cofre do sistema indisponível; as chaves ficam em {}",
                        file_vault.display()
                    );
                }
                f(&FileVault::new(&file_vault))
            })
            .join()
            .ok()
    })
}

pub struct E2ee {
    user: UserId,
    device: DeviceId,
    profile: String,
    account: Option<Account>,
    /// A conta que acabamos de criar, esperando o servidor confirmar que foi
    /// ela que ficou (`AccountKeys`).
    creating_account: Option<Account>,
    /// A senha digitada, até a conta abrir.
    password: Option<String>,
    /// Chaves das conversas, abertas, e as que chegaram antes da conta abrir.
    keys: HashMap<ConversationId, Key>,
    sealed_keys: Vec<ConversationKey>,
    /// Pedidos de chave que chegaram antes da conta abrir.
    needed: Vec<(ConversationId, UserId, Vec<u8>)>,
    /// Conversas cuja chave nós criamos e esperamos voltar do servidor.
    creating: HashSet<ConversationId>,
    /// Texto das mensagens do modelo antigo que este aparelho tinha lido.
    legacy: HashMap<MessageId, String>,
    /// Prévia de link que veio cifrada junto do texto (`links.rs`).
    previews: HashMap<MessageId, crate::links::Preview>,
    /// Textos esperando a chave da conversa para sair.
    outbox: HashMap<ConversationId, Vec<String>>,
    /// Mensagens esperando a chave da conversa para abrir.
    waiting: HashMap<MessageId, ConversationId>,
}

impl E2ee {
    /// Prepara as chaves de `user` neste perfil. A conta só abre no
    /// [`E2ee::welcome`], com a chave guardada no aparelho ou com a senha.
    pub fn open(profile: &str, user: UserId, device: DeviceId) -> Result<Self, String> {
        let texts: Option<PathBuf> = profile_file(profile, &format!("{}.textos", user.0));
        let legacy = texts
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| {
                with_vault(profile, |vault| {
                    crypto::open_local_with(vault, &user.0.to_string(), &bytes).ok()
                })
                .flatten()
            })
            .and_then(|plain| serde_json::from_slice(&plain).ok())
            .unwrap_or_default();
        Ok(Self::empty(profile, user, device, legacy))
    }

    fn empty(
        profile: &str,
        user: UserId,
        device: DeviceId,
        legacy: HashMap<MessageId, String>,
    ) -> Self {
        Self {
            user,
            device,
            profile: profile.to_string(),
            account: None,
            creating_account: None,
            password: None,
            keys: HashMap::new(),
            sealed_keys: Vec::new(),
            needed: Vec::new(),
            creating: HashSet::new(),
            legacy,
            previews: HashMap::new(),
            outbox: HashMap::new(),
            waiting: HashMap::new(),
        }
    }

    /// Só em memória, para os testes.
    #[cfg(test)]
    pub fn in_memory(user: UserId) -> Self {
        Self::empty("", user, DeviceId(user.0), HashMap::new())
    }

    pub fn user(&self) -> UserId {
        self.user
    }

    pub fn device(&self) -> DeviceId {
        self.device
    }

    /// A conta está aberta.
    pub fn ready(&self) -> bool {
        self.account.is_some()
    }

    /// A senha digitada no login ou no cadastro, para abrir a conta.
    pub fn set_password(&mut self, password: String) {
        self.password = Some(password);
    }

    fn vault_name(&self) -> String {
        format!("{}/conta", self.user.0)
    }

    fn saved_key(&self) -> Option<Key> {
        if self.profile.is_empty() {
            return None;
        }
        let name = self.vault_name();
        with_vault(&self.profile, |vault| vault.get(&name).ok().flatten())
            .flatten()
            .and_then(|key| key.try_into().ok())
    }

    fn save_key(&self, key: &Key) {
        if self.profile.is_empty() {
            return;
        }
        let name = self.vault_name();
        let saved = with_vault(&self.profile, |vault| vault.set(&name, key).is_ok());
        if saved != Some(true) {
            crate::diag::report("chaves: não deu para guardar a chave da conta neste aparelho");
        }
    }

    /// O `Welcome` chegou com a chave da conta que o servidor guarda (ou
    /// nenhuma, numa conta que ainda não tem). Abre a conta com a chave
    /// guardada aqui ou com a senha; sem nenhuma das duas, pede a senha.
    /// Devolve as conversas que ficaram prontas.
    pub fn welcome(
        &mut self,
        stored: Option<AccountKeys>,
        out: &mut Vec<ClientMessage>,
    ) -> Result<Vec<ConversationId>, NeedPassword> {
        if self.account.is_some() {
            return Ok(Vec::new());
        }
        match stored {
            Some(keys) => {
                let bundle = bundle_of(&keys);
                if let Some(key) = self.saved_key()
                    && let Ok(account) = Account::from_saved(&key, &bundle)
                {
                    return Ok(self.opened(account, out));
                }
                let Some(password) = self.password.clone() else {
                    return Err(NeedPassword);
                };
                match Account::unlock(&password, &bundle) {
                    Ok(account) => {
                        self.save_key(account.key());
                        Ok(self.opened(account, out))
                    }
                    Err(_) => {
                        // A senha não abre a chave guardada (trocada por um
                        // app antigo, ou recuperada por e-mail): chave nova;
                        // os outros membros entregam as conversas de novo.
                        crate::diag::report(
                            "chaves: a senha não abre a chave da conta; criando outra",
                        );
                        self.create_account(&password, true, out);
                        Ok(Vec::new())
                    }
                }
            }
            None => {
                let Some(password) = self.password.clone() else {
                    return Err(NeedPassword);
                };
                self.create_account(&password, false, out);
                Ok(Vec::new())
            }
        }
    }

    fn create_account(&mut self, password: &str, replace: bool, out: &mut Vec<ClientMessage>) {
        match Account::create(password) {
            Ok((account, bundle)) => {
                self.creating_account = Some(account);
                out.push(ClientMessage::SetAccountKeys {
                    keys: keys_of(bundle),
                    replace,
                });
            }
            Err(err) => crate::diag::report(format!("chaves: criar a chave da conta: {err}")),
        }
    }

    /// O servidor disse qual chave da conta ficou (resposta ao
    /// `SetAccountKeys`): a nossa, ou a de outro aparelho que criou antes.
    pub fn account_keys(
        &mut self,
        keys: AccountKeys,
        out: &mut Vec<ClientMessage>,
    ) -> Vec<ConversationId> {
        if self.account.is_some() {
            return Vec::new();
        }
        let account = match self.creating_account.take() {
            Some(mine) if mine.public().as_slice() == keys.public.0.as_slice() => Some(mine),
            _ => self
                .password
                .as_deref()
                .and_then(|password| Account::unlock(password, &bundle_of(&keys)).ok()),
        };
        match account {
            Some(account) => {
                self.save_key(account.key());
                self.opened(account, out)
            }
            None => {
                crate::diag::report("chaves: a chave da conta do servidor não abre com a senha");
                Vec::new()
            }
        }
    }

    fn opened(&mut self, account: Account, out: &mut Vec<ClientMessage>) -> Vec<ConversationId> {
        self.account = Some(account);
        self.password = None;
        let sealed = std::mem::take(&mut self.sealed_keys);
        let mut ready = self.open_keys(sealed, out);
        for (conversation, user, public) in std::mem::take(&mut self.needed) {
            self.key_needed(conversation, user, &public, out);
        }
        ready.sort_by_key(|c| c.0);
        ready.dedup();
        ready
    }

    /// A mesma chave da conta trancada pela senha nova (`ChangePassword`).
    pub fn rewrap(&self, password: &str) -> Option<AccountKeys> {
        let bundle = self.account.as_ref()?.bundle(password).ok()?;
        Some(keys_of(bundle))
    }

    /// Chegaram chaves de conversas. Devolve as conversas que ficaram prontas.
    pub fn conversation_keys(
        &mut self,
        keys: Vec<ConversationKey>,
        out: &mut Vec<ClientMessage>,
    ) -> Vec<ConversationId> {
        if self.account.is_none() {
            self.sealed_keys.extend(keys);
            return Vec::new();
        }
        self.open_keys(keys, out)
    }

    fn open_keys(
        &mut self,
        keys: Vec<ConversationKey>,
        out: &mut Vec<ClientMessage>,
    ) -> Vec<ConversationId> {
        let Some(account) = &self.account else {
            return Vec::new();
        };
        let mut ready = Vec::new();
        for ConversationKey {
            conversation_id,
            sealed,
        } in keys
        {
            match account.open_conversation_key(conversation_id.0.as_bytes(), &sealed.0) {
                Ok(key) => {
                    self.keys.insert(conversation_id, key);
                    self.creating.remove(&conversation_id);
                    ready.push(conversation_id);
                }
                Err(err) => {
                    crate::diag::report(format!("chaves: a chave de uma conversa não abriu: {err}"))
                }
            }
        }
        for conversation in &ready {
            self.flush(*conversation, out);
        }
        ready
    }

    /// `user` ainda não tem a chave da conversa: se somos nós, criamos uma
    /// (o servidor diz que ninguém tem); se temos, entregamos.
    pub fn key_needed(
        &mut self,
        conversation: ConversationId,
        user: UserId,
        public: &[u8],
        out: &mut Vec<ClientMessage>,
    ) {
        if self.account.is_none() {
            self.needed.push((conversation, user, public.to_vec()));
            return;
        }
        let key = match self.keys.get(&conversation) {
            Some(key) => *key,
            None if user == self.user && self.creating.insert(conversation) => {
                match account::new_key() {
                    Ok(key) => key,
                    Err(err) => {
                        crate::diag::report(format!("chaves: criar a chave da conversa: {err}"));
                        return;
                    }
                }
            }
            None => return,
        };
        match account::seal_to(public, conversation.0.as_bytes(), &key) {
            Ok(sealed) => out.push(ClientMessage::ShareConversationKey {
                conversation_id: conversation,
                user_id: user,
                sealed: Sealed(sealed),
            }),
            Err(err) => crate::diag::report(format!("chaves: entregar a chave da conversa: {err}")),
        }
    }

    /// A conversa já tem chave neste aparelho.
    #[cfg(test)]
    pub fn has_key(&self, conversation: ConversationId) -> bool {
        self.keys.contains_key(&conversation)
    }

    fn check_length(text: &str) -> Result<(), String> {
        if crate::links::split(text).0.chars().count() > MAX_MESSAGE_CHARS {
            return Err(format!(
                "A mensagem passou de {MAX_MESSAGE_CHARS} caracteres."
            ));
        }
        Ok(())
    }

    /// Cifra e manda, ou guarda até a chave da conversa chegar.
    pub fn send(
        &mut self,
        conversation: ConversationId,
        text: String,
        out: &mut Vec<ClientMessage>,
    ) -> Result<(), String> {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        Self::check_length(&text)?;
        self.outbox.entry(conversation).or_default().push(text);
        self.flush(conversation, out);
        Ok(())
    }

    /// Cifra o texto novo de uma mensagem já enviada (`EditMessage`).
    pub fn seal(&mut self, conversation: ConversationId, text: &str) -> Result<Sealed, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("A mensagem está vazia.".into());
        }
        Self::check_length(text)?;
        let key = self
            .keys
            .get(&conversation)
            .ok_or("a chave desta conversa ainda não chegou; tente de novo em instantes")?;
        account::seal_text(
            key,
            conversation.0.as_bytes(),
            self.user.0.as_bytes(),
            text.as_bytes(),
        )
        .map(Sealed)
        .map_err(|err| format!("não deu para cifrar: {err}"))
    }

    /// A mensagem foi editada: a cópia antiga do texto não vale mais.
    pub fn forget_text(&mut self, id: MessageId) {
        self.legacy.remove(&id);
    }

    /// Quantas mensagens estão esperando a chave da conversa.
    pub fn queued(&self) -> usize {
        self.outbox.values().map(Vec::len).sum()
    }

    fn flush(&mut self, conversation: ConversationId, out: &mut Vec<ClientMessage>) {
        let Some(key) = self.keys.get(&conversation) else {
            return;
        };
        let Some(texts) = self.outbox.remove(&conversation) else {
            return;
        };
        for text in texts {
            match account::seal_text(
                key,
                conversation.0.as_bytes(),
                self.user.0.as_bytes(),
                text.as_bytes(),
            ) {
                Ok(sealed) => out.push(ClientMessage::SendMessage {
                    conversation_id: conversation,
                    sealed: Sealed(sealed),
                }),
                Err(err) => eprintln!("cifrar: {err}"),
            }
        }
    }

    /// Preenche o `text` de uma mensagem que veio do servidor.
    pub fn reveal(&mut self, message: &mut ChatMessage) {
        let Some(sealed) = &message.sealed else {
            return;
        };
        if !account::is_text(&sealed.0) {
            // Do modelo antigo (MLS): só a cópia lida antes.
            let text = self.legacy.get(&message.id).cloned();
            match text {
                Some(text) => self.show(message, &text),
                None => message.text = OLD.into(),
            }
            return;
        }
        let Some(key) = self.keys.get(&message.conversation_id) else {
            self.waiting.insert(message.id, message.conversation_id);
            message.text = DECRYPTING.into();
            return;
        };
        self.waiting.remove(&message.id);
        match account::open_text(
            key,
            message.conversation_id.0.as_bytes(),
            message.author_id.0.as_bytes(),
            &sealed.0,
        ) {
            Ok(text) => {
                let text = String::from_utf8_lossy(&text).into_owned();
                self.show(message, &text);
            }
            Err(_) => message.text = UNREADABLE.into(),
        }
    }

    /// Separa o texto que aparece da prévia de link que veio junto.
    fn show(&mut self, message: &mut ChatMessage, plain: &str) {
        let (text, preview) = crate::links::split(plain);
        message.text = text.to_string();
        match preview {
            Some(preview) => {
                self.previews.insert(message.id, preview);
            }
            None => {
                self.previews.remove(&message.id);
            }
        }
    }

    /// A prévia de link de uma mensagem já aberta.
    pub fn preview(&self, id: MessageId) -> Option<&crate::links::Preview> {
        self.previews.get(&id)
    }

    /// A mensagem ainda espera a chave da conversa para abrir.
    pub fn is_waiting(&self, id: MessageId) -> bool {
        self.waiting.contains_key(&id)
    }

    /// Saímos da conversa: a chave daqui some.
    pub fn forget(&mut self, conversation: ConversationId) {
        self.keys.remove(&conversation);
        self.outbox.remove(&conversation);
    }

    /// A chave da mídia da chamada, tirada da chave da conversa. `None`
    /// enquanto ela não chegou.
    pub fn media_key(&mut self, conversation: ConversationId) -> Option<(u64, Vec<u8>)> {
        let key = self.keys.get(&conversation)?;
        account::media_key(key, crate::sframe::KEY_LEN)
            .ok()
            .map(|secret| (0, secret))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn user(n: u128) -> UserId {
        UserId(Uuid::from_u128(n))
    }

    fn take(out: &mut Vec<ClientMessage>) -> Vec<ClientMessage> {
        std::mem::take(out)
    }

    fn message(
        id: i64,
        conversation: ConversationId,
        author: UserId,
        sealed: &Sealed,
    ) -> ChatMessage {
        ChatMessage {
            id: MessageId(id),
            conversation_id: conversation,
            author_id: author,
            author_name: String::new(),
            text: String::new(),
            sealed: Some(sealed.clone()),
            sent_at_ms: 0,
            edited: false,
            audio: None,
            file: None,
        }
    }

    /// Um servidor de mentira, só com o que `keys.rs` guarda.
    #[derive(Default)]
    struct Server {
        accounts: HashMap<UserId, AccountKeys>,
        keys: HashMap<(ConversationId, UserId), Sealed>,
    }

    impl Server {
        /// Trata o que o app mandou e devolve o que o servidor responderia
        /// a ele (e entrega as chaves às outras pessoas em `others`).
        fn handle(
            &mut self,
            from: UserId,
            sent: Vec<ClientMessage>,
            apps: &mut [(&mut E2ee, UserId)],
        ) {
            let mut queue: Vec<(UserId, ClientMessage)> =
                sent.into_iter().map(|m| (from, m)).collect();
            while let Some((from, msg)) = queue.pop() {
                let mut out = Vec::new();
                match msg {
                    ClientMessage::SetAccountKeys { keys, replace } => {
                        if replace {
                            self.accounts.remove(&from);
                        }
                        let stored = self.accounts.entry(from).or_insert(keys).clone();
                        for (app, id) in apps.iter_mut() {
                            if *id == from {
                                app.account_keys(stored.clone(), &mut out);
                            }
                        }
                    }
                    ClientMessage::ShareConversationKey {
                        conversation_id,
                        user_id,
                        sealed,
                    } => {
                        self.keys
                            .entry((conversation_id, user_id))
                            .or_insert(sealed.clone());
                        for (app, id) in apps.iter_mut() {
                            if *id == user_id {
                                app.conversation_keys(
                                    vec![ConversationKey {
                                        conversation_id,
                                        sealed: sealed.clone(),
                                    }],
                                    &mut out,
                                );
                            }
                        }
                    }
                    _ => {}
                }
                queue.extend(out.into_iter().map(|m| (from, m)));
            }
        }
    }

    #[test]
    fn conta_nova_cria_chave_e_outro_aparelho_le_o_historico_com_a_senha() {
        let conv = ConversationId(Uuid::from_u128(77));
        let (a, b) = (user(1), user(2));
        let mut server = Server::default();
        let mut out = Vec::new();

        // Ana e Bia entram pela primeira vez: criam a chave da conta.
        let mut ana = E2ee::in_memory(a);
        ana.set_password("senha da ana".into());
        assert!(ana.welcome(None, &mut out).unwrap().is_empty());
        server.handle(a, take(&mut out), &mut [(&mut ana, a)]);
        assert!(ana.ready());
        let mut bia = E2ee::in_memory(b);
        bia.set_password("senha da bia".into());
        bia.welcome(None, &mut out).unwrap();
        server.handle(b, take(&mut out), &mut [(&mut bia, b)]);

        // Ana escreve antes de haver chave: espera.
        ana.send(conv, "oi bia".into(), &mut out).unwrap();
        assert!(out.is_empty());
        assert_eq!(ana.queued(), 1);

        // Ninguém tem a chave: o servidor pede a cada um que crie; a de Ana
        // chega primeiro e vale.
        let public = |s: &Server, u: UserId| s.accounts[&u].public.0.clone();
        ana.key_needed(conv, a, &public(&server, a), &mut out);
        let sent = take(&mut out);
        server.handle(a, sent, &mut [(&mut ana, a)]);
        assert!(ana.has_key(conv));
        // A mensagem que esperava saiu.
        let sent = take(&mut out);
        assert!(sent.is_empty(), "o flush sai pelo servidor de mentira");
        // Bia ainda não tem: Ana entrega.
        ana.key_needed(conv, b, &public(&server, b), &mut out);
        let sent = take(&mut out);
        server.handle(a, sent, &mut [(&mut ana, a), (&mut bia, b)]);
        assert!(bia.has_key(conv));

        let sealed = bia.seal(conv, "oi ana").unwrap();
        let mut at_ana = message(1, conv, b, &sealed);
        ana.reveal(&mut at_ana);
        assert_eq!(at_ana.text, "oi ana");
        // A própria mensagem também abre.
        let mut own = message(1, conv, b, &sealed);
        bia.reveal(&mut own);
        assert_eq!(own.text, "oi ana");
        // Autor trocado pelo servidor: não abre.
        let mut forged = message(1, conv, a, &sealed);
        ana.reveal(&mut forged);
        assert_eq!(forged.text, UNREADABLE);

        // Bia entra de outro computador, só com a senha: lê o histórico.
        let mut other_pc = E2ee::in_memory(b);
        other_pc.set_password("senha da bia".into());
        let stored = server.accounts[&b].clone();
        other_pc.welcome(Some(stored), &mut out).unwrap();
        assert!(other_pc.ready());
        let mut history = message(1, conv, b, &sealed);
        other_pc.reveal(&mut history);
        assert_eq!(history.text, DECRYPTING, "espera a chave da conversa");
        let key = server.keys[&(conv, b)].clone();
        let ready = other_pc.conversation_keys(
            vec![ConversationKey {
                conversation_id: conv,
                sealed: key,
            }],
            &mut out,
        );
        assert_eq!(ready, [conv]);
        assert!(other_pc.is_waiting(MessageId(1)));
        other_pc.reveal(&mut history);
        assert_eq!(history.text, "oi ana");

        // Sem senha e sem chave guardada: pede a senha.
        let mut no_password = E2ee::in_memory(b);
        assert_eq!(
            no_password.welcome(Some(server.accounts[&b].clone()), &mut out),
            Err(NeedPassword)
        );

        // Todos têm a mesma chave de chamada.
        assert_eq!(ana.media_key(conv), bia.media_key(conv));
        assert_eq!(bia.media_key(conv), other_pc.media_key(conv));
        assert!(ana.media_key(conv).is_some());
    }

    #[test]
    fn senha_que_nao_abre_cria_chave_nova_e_troca_a_do_servidor() {
        let a = user(1);
        let mut out = Vec::new();
        let (_, old) = Account::create("senha antiga").unwrap();
        let mut ana = E2ee::in_memory(a);
        ana.set_password("senha nova".into());
        assert!(
            ana.welcome(Some(keys_of(old)), &mut out)
                .unwrap()
                .is_empty()
        );
        let [
            ClientMessage::SetAccountKeys {
                keys,
                replace: true,
            },
        ] = &take(&mut out)[..]
        else {
            panic!()
        };
        ana.account_keys(keys.clone(), &mut out);
        assert!(ana.ready());
    }

    #[test]
    fn mensagem_do_modelo_antigo_mostra_a_copia_ou_o_aviso() {
        let conv = ConversationId(Uuid::from_u128(5));
        let mut ana = E2ee::in_memory(user(1));
        ana.legacy.insert(MessageId(1), "lida antes".into());
        let mls = Sealed(vec![0, 1, 2, 3]);
        let mut read = message(1, conv, user(2), &mls);
        ana.reveal(&mut read);
        assert_eq!(read.text, "lida antes");
        let mut unread = message(2, conv, user(2), &mls);
        ana.reveal(&mut unread);
        assert_eq!(unread.text, OLD);
    }
}
