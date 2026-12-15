//! Estado do servidor: o banco PostgreSQL e o canal de eventos ao vivo.
//!
//! As consultas usam `sqlx::query`/`query_as` comuns (checadas ao rodar, não
//! ao compilar), assim o projeto compila sem precisar de um banco ligado.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use protocol::{
    AttachmentId, Audio, ChatMessage, ConversationId, ConversationKind, ConversationSummary,
    FileAttachment, MAX_SEALED_BYTES, MessageId, OLDER_PAGE, Sealed, ServerMessage, UserId,
};
use sqlx::PgPool;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::auth::normalize_username;
use crate::calls::{LiveKitConfig, Presence};
use crate::login_limit::{LoginLimit, LoginLimiter};
use crate::mls::Online;

/// A "Sala do Grupo", criada pela primeira migração. Todo usuário novo entra nela.
pub const GROUP_ROOM: ConversationId = protocol::GROUP_ROOM;

/// Quantas mensagens o histórico de uma conversa devolve, das mais recentes.
pub const HISTORY_LIMIT: usize = 100;

/// Um pedaço do histórico, da mais antiga para a mais nova.
#[derive(Debug)]
pub struct Page {
    pub messages: Vec<ChatMessage>,
    /// Existem mensagens mais antigas que a primeira da página.
    pub has_more: bool,
}

/// Um evento ao vivo e quem pode recebê-lo.
#[derive(Debug, Clone)]
pub struct Event {
    pub recipients: Vec<UserId>,
    /// Só para estes aparelhos (as mensagens do MLS e os avisos de um
    /// aparelho); `None`: para todos os aparelhos de `recipients`.
    pub devices: Option<Vec<protocol::DeviceId>>,
    pub message: ServerMessage,
}

/// Estado compartilhado entre todas as conexões.
///
/// `Clone` aqui é barato: `PgPool` e `Sender` são ponteiros para os mesmos dados.
#[derive(Clone)]
pub struct AppState {
    pub(crate) listening: Arc<
        std::sync::Mutex<
            std::collections::HashMap<UserId, (std::time::Instant, protocol::ListeningActivity)>,
        >,
    >,
    pub(crate) db: PgPool,
    /// Canal que entrega cada evento para todas as conexões abertas; cada uma
    /// descarta o que não for para ela.
    events: broadcast::Sender<Event>,
    pub(crate) login_limiter: Arc<LoginLimiter>,
    /// Pasta onde ficam os arquivos dos anexos.
    pub(crate) attachments_dir: Arc<PathBuf>,
    /// `None` quando o LiveKit não foi configurado: `JoinCall` responde erro.
    pub(crate) livekit: Option<Arc<LiveKitConfig>>,
    /// Quem está em cada chamada, para a lista mostrar "▪ 3 na sala".
    pub(crate) calls: Arc<Presence>,
    /// Quem está conectado agora, para escolher quem muda o grupo MLS.
    pub(crate) online: Arc<Online>,
    /// Quem entrega o código de recuperação de senha (V6-04).
    pub(crate) mailer: Arc<dyn crate::mail::Mailer>,
    /// Por conversa, quem foi escolhido para mudar o grupo MLS e desde
    /// quando: passado `stall_timeout` sem agir, a vez passa a outro.
    pub(crate) stalls: Arc<std::sync::Mutex<HashMap<ConversationId, crate::mls::Stall>>>,
    pub(crate) stall_timeout: std::time::Duration,
    pub(crate) device_approval: bool,
    /// Quando o log disse pela última vez por que o grupo de cada conversa
    /// está parado (no máximo uma vez por minuto por conversa).
    pub(crate) stuck_logged: Arc<std::sync::Mutex<HashMap<ConversationId, std::time::Instant>>>,
}

/// Uma linha da consulta de mensagens, antes de virar `ChatMessage`.
#[derive(sqlx::FromRow)]
struct MessageRow {
    id: i64,
    conversation_id: Uuid,
    author_id: Uuid,
    author_name: String,
    sealed: Option<Vec<u8>>,
    edited: bool,
    sent_at_ms: i64,
    /// Preenchidos só numa mensagem de áudio.
    attachment_id: Option<Uuid>,
    duration_ms: Option<i32>,
    file_name: Option<String>,
    content_type: Option<String>,
    size_bytes: Option<i32>,
}

impl From<MessageRow> for ChatMessage {
    fn from(row: MessageRow) -> Self {
        ChatMessage {
            id: MessageId(row.id),
            conversation_id: ConversationId(row.conversation_id),
            author_id: UserId(row.author_id),
            author_name: row.author_name,
            text: String::new(),
            sealed: row.sealed.map(Sealed),
            edited: row.edited,
            sent_at_ms: row.sent_at_ms.max(0) as u64,
            audio: row
                .attachment_id
                .zip(row.duration_ms)
                .map(|(id, duration_ms)| Audio {
                    attachment_id: AttachmentId(id),
                    duration_ms: duration_ms.max(0) as u32,
                }),
            file: row
                .attachment_id
                .zip(row.file_name)
                .map(|(id, name)| FileAttachment {
                    attachment_id: AttachmentId(id),
                    name,
                    content_type: row.content_type.unwrap_or_default(),
                    size_bytes: row.size_bytes.unwrap_or_default().max(0) as u32,
                }),
        }
    }
}

/// Uma conversa com a última mensagem, quando houver (`LEFT JOIN`).
#[derive(sqlx::FromRow)]
struct SummaryRow {
    id: Uuid,
    name: String,
    kind: String,
    other_id: Option<Uuid>,
    message_id: Option<i64>,
    author_id: Option<Uuid>,
    author_name: Option<String>,
    sealed: Option<Vec<u8>>,
    edited: Option<bool>,
    sent_at_ms: Option<i64>,
    attachment_id: Option<Uuid>,
    duration_ms: Option<i32>,
    file_name: Option<String>,
    content_type: Option<String>,
    size_bytes: Option<i32>,
}

/// Abre o pool de conexões e aplica as migrações que faltam.
pub async fn connect(database_url: &str) -> Result<PgPool, sqlx::Error> {
    let pool = PgPool::connect(database_url).await?;
    // `migrate!` embute os arquivos de `migrations/` no binário.
    sqlx::migrate!().run(&pool).await?;
    Ok(pool)
}

/// Registra o erro do banco no log e devolve uma frase para a pessoa.
pub(crate) fn db_error(err: sqlx::Error) -> String {
    tracing::error!(%err, "erro no banco");
    "Erro no servidor, tente de novo.".into()
}

impl AppState {
    pub fn new(db: PgPool) -> Self {
        Self::with_login_limit(db, LoginLimit::default())
    }

    /// Igual a `new`, com outro limite de tentativas de login (os testes usam
    /// prazos de segundos).
    pub fn with_login_limit(db: PgPool, limit: LoginLimit) -> Self {
        // Todas as conexões dividem o canal; uma que fica para trás mais que
        // isso é fechada (ver `ws::chat`). Com folga para rajadas de commits MLS
        // e mensagens num grupo cheio.
        let (events, _) = broadcast::channel(1024);
        Self {
            listening: Arc::default(),
            db,
            events,
            login_limiter: Arc::new(LoginLimiter::new(limit)),
            attachments_dir: Arc::new(PathBuf::from("anexos")),
            livekit: None,
            calls: Arc::default(),
            online: Arc::default(),
            mailer: Arc::new(crate::mail::LogMailer),
            stalls: Arc::default(),
            stuck_logged: Arc::default(),
            stall_timeout: std::time::Duration::from_secs(20),
            device_approval: false,
        }
    }

    /// Aparelho novo espera aprovação num aparelho já aprovado. Desligado
    /// desde 15/12/2026: a senha já abre a chave da conta, e o Jobiss quer
    /// entrar de qualquer lugar e já ver as mensagens. Os testes da
    /// aprovação ligam.
    pub fn with_device_approval(mut self) -> Self {
        self.device_approval = true;
        self
    }

    /// Quanto tempo o `committer` escolhido tem para agir antes de a vez
    /// passar a outro membro online (os testes usam um prazo curto).
    pub fn with_stall_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.stall_timeout = timeout;
        self
    }

    /// Troca quem manda o código de recuperação de senha (padrão: o log).
    pub fn with_mailer(mut self, mailer: Arc<dyn crate::mail::Mailer>) -> Self {
        self.mailer = mailer;
        self
    }

    /// Liga as chamadas, com o LiveKit e a chave que assina os tokens.
    pub fn with_livekit(mut self, config: LiveKitConfig) -> Self {
        self.livekit = Some(Arc::new(config));
        self
    }

    /// Troca a pasta dos anexos (padrão: `anexos/`, a partir de onde o
    /// servidor foi aberto).
    pub fn with_attachments_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.attachments_dir = Arc::new(dir.into());
        self
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    /// Entrega um evento ao vivo para as conexões de `recipients`.
    pub(crate) fn emit(&self, recipients: Vec<UserId>, message: ServerMessage) {
        // `send` só falha quando ninguém está ouvindo, o que não é um erro aqui.
        let _ = self.events.send(Event {
            recipients,
            devices: None,
            message,
        });
    }

    /// Entrega um evento ao vivo só para as conexões destes aparelhos.
    pub(crate) fn emit_devices(&self, devices: Vec<protocol::DeviceId>, message: ServerMessage) {
        if devices.is_empty() {
            return;
        }
        let _ = self.events.send(Event {
            recipients: Vec::new(),
            devices: Some(devices),
            message,
        });
    }

    /// Conversas de que o usuário participa, as com mensagem mais nova primeiro.
    pub async fn summaries(&self, user: UserId) -> Result<Vec<ConversationSummary>, String> {
        self.query_summaries(user, None).await
    }

    /// Uma conversa só, como apareceria na lista do usuário.
    pub(crate) async fn summary(
        &self,
        user: UserId,
        id: ConversationId,
    ) -> Result<Option<ConversationSummary>, String> {
        Ok(self.query_summaries(user, Some(id)).await?.pop())
    }

    /// `only` filtra uma conversa; `None` traz todas.
    async fn query_summaries(
        &self,
        user: UserId,
        only: Option<ConversationId>,
    ) -> Result<Vec<ConversationSummary>, String> {
        // `LATERAL` deixa a subconsulta enxergar `c.id`: pega só a última mensagem
        // de cada conversa. Conversa direta não tem nome próprio: mostra o da
        // outra pessoa.
        let rows: Vec<SummaryRow> = sqlx::query_as(
            "SELECT c.id, c.kind,
                    CASE WHEN c.kind = 'direct' THEN COALESCE((
                        SELECT o.username FROM conversation_members om
                        JOIN users o ON o.id = om.user_id
                        WHERE om.conversation_id = c.id AND om.user_id <> $1
                        LIMIT 1
                    ), c.name) ELSE c.name END AS name,
                    CASE WHEN c.kind = 'direct' THEN (
                        SELECT om.user_id FROM conversation_members om
                        WHERE om.conversation_id = c.id AND om.user_id <> $1
                        LIMIT 1
                    ) END AS other_id,
                    last.id AS message_id, last.author_id, u.username AS author_name, last.sealed,
                    (last.edited_at IS NOT NULL) AS edited,
                    (EXTRACT(EPOCH FROM last.sent_at) * 1000)::BIGINT AS sent_at_ms,
                    last.attachment_id, a.duration_ms, a.file_name, a.content_type, a.size_bytes
             FROM conversation_members cm
             JOIN conversations c ON c.id = cm.conversation_id
             LEFT JOIN LATERAL (
                 SELECT id, author_id, sealed, edited_at, sent_at, attachment_id FROM messages
                 WHERE conversation_id = c.id
                 ORDER BY id DESC LIMIT 1
             ) last ON true
             LEFT JOIN users u ON u.id = last.author_id
             LEFT JOIN attachments a ON a.id = last.attachment_id
             WHERE cm.user_id = $1 AND ($2::UUID IS NULL OR c.id = $2)
             ORDER BY last.sent_at DESC NULLS LAST, c.created_at",
        )
        .bind(user.0)
        .bind(only.map(|id| id.0))
        .fetch_all(&self.db)
        .await
        .map_err(db_error)?;

        Ok(rows
            .into_iter()
            .map(|row| {
                // Os campos da mensagem vêm todos juntos ou todos nulos.
                let last_message = match (
                    row.message_id,
                    row.author_id,
                    row.author_name,
                    row.sent_at_ms,
                ) {
                    (Some(id), Some(author_id), Some(author_name), Some(sent_at_ms)) => {
                        Some(ChatMessage::from(MessageRow {
                            id,
                            conversation_id: row.id,
                            author_id,
                            author_name,
                            sealed: row.sealed,
                            edited: row.edited.unwrap_or(false),
                            sent_at_ms,
                            attachment_id: row.attachment_id,
                            duration_ms: row.duration_ms,
                            file_name: row.file_name,
                            content_type: row.content_type,
                            size_bytes: row.size_bytes,
                        }))
                    }
                    _ => None,
                };
                ConversationSummary {
                    id: ConversationId(row.id),
                    name: row.name,
                    kind: if row.kind == "direct" {
                        ConversationKind::Direct
                    } else {
                        ConversationKind::Group
                    },
                    last_message,
                    other_id: row.other_id.map(UserId),
                }
            })
            .collect())
    }

    /// As últimas `HISTORY_LIMIT` mensagens.
    /// `None` quando a conversa não existe ou o usuário não participa dela.
    pub async fn history(&self, user: UserId, id: ConversationId) -> Result<Option<Page>, String> {
        if !self.is_member(user, id).await? {
            return Ok(None);
        }
        self.page(id, None, HISTORY_LIMIT).await.map(Some)
    }

    /// Até `OLDER_PAGE` mensagens anteriores a `before`. `None` como em `history`.
    pub async fn older(
        &self,
        user: UserId,
        id: ConversationId,
        before: MessageId,
    ) -> Result<Option<Page>, String> {
        if !self.is_member(user, id).await? {
            return Ok(None);
        }
        self.page(id, Some(before), OLDER_PAGE).await.map(Some)
    }

    /// As `limit` mensagens mais novas da conversa com id menor que `before`
    /// (ou todas, sem `before`).
    async fn page(
        &self,
        id: ConversationId,
        before: Option<MessageId>,
        limit: usize,
    ) -> Result<Page, String> {
        // Pede uma a mais só para saber se ainda tem coisa antes.
        let mut rows: Vec<MessageRow> = sqlx::query_as(
            "SELECT m.id, m.conversation_id, m.author_id, u.username AS author_name, m.sealed,
                    (m.edited_at IS NOT NULL) AS edited,
                    (EXTRACT(EPOCH FROM m.sent_at) * 1000)::BIGINT AS sent_at_ms,
                    m.attachment_id, a.duration_ms, a.file_name, a.content_type, a.size_bytes
             FROM messages m
             JOIN users u ON u.id = m.author_id
             LEFT JOIN attachments a ON a.id = m.attachment_id
             WHERE m.conversation_id = $1 AND ($2::BIGINT IS NULL OR m.id < $2)
             ORDER BY m.id DESC
             LIMIT $3",
        )
        .bind(id.0)
        .bind(before.map(|b| b.0))
        .bind(limit as i64 + 1)
        .fetch_all(&self.db)
        .await
        .map_err(db_error)?;
        let has_more = rows.len() > limit;
        rows.truncate(limit);
        // Veio da mais nova para a mais antiga; a tela quer o contrário.
        rows.reverse();
        Ok(Page {
            messages: rows.into_iter().map(ChatMessage::from).collect(),
            has_more,
        })
    }

    /// Guarda a mensagem cifrada e avisa as conexões de quem participa da
    /// conversa. O servidor não lê o texto: só confere o tamanho.
    pub async fn post(
        &self,
        conversation_id: ConversationId,
        author_id: UserId,
        sealed: &Sealed,
    ) -> Result<ChatMessage, String> {
        if sealed.0.is_empty() {
            return Err("A mensagem está vazia.".into());
        }
        if sealed.0.len() > MAX_SEALED_BYTES {
            return Err("A mensagem é grande demais.".into());
        }
        if !self.is_member(author_id, conversation_id).await? {
            return Err("Essa conversa não existe.".into());
        }
        self.insert_message(conversation_id, author_id, Some(sealed), None)
            .await
    }

    /// Manda uma mensagem de áudio com um anexo que o próprio autor enviou.
    pub async fn post_audio(
        &self,
        conversation_id: ConversationId,
        author_id: UserId,
        attachment_id: AttachmentId,
    ) -> Result<ChatMessage, String> {
        if !self.is_member(author_id, conversation_id).await? {
            return Err("Essa conversa não existe.".into());
        }
        let (owned,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (
                 SELECT 1 FROM attachments
                 WHERE id = $1 AND uploader_id = $2 AND duration_ms IS NOT NULL
             )",
        )
        .bind(attachment_id.0)
        .bind(author_id.0)
        .fetch_one(&self.db)
        .await
        .map_err(db_error)?;
        if !owned {
            return Err("Esse áudio não existe.".into());
        }
        self.insert_message(conversation_id, author_id, None, Some(attachment_id))
            .await
    }

    /// Envia um arquivo já salvo por quem está nesta conversa.
    pub async fn post_file(
        &self,
        conversation_id: ConversationId,
        author_id: UserId,
        attachment_id: AttachmentId,
    ) -> Result<ChatMessage, String> {
        if !self.is_member(author_id, conversation_id).await? {
            return Err("Essa conversa não existe.".into());
        }
        let (owned,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (
                 SELECT 1 FROM attachments
                 WHERE id = $1 AND uploader_id = $2 AND file_name IS NOT NULL
             )",
        )
        .bind(attachment_id.0)
        .bind(author_id.0)
        .fetch_one(&self.db)
        .await
        .map_err(db_error)?;
        if !owned {
            return Err("Esse arquivo não existe.".into());
        }
        self.insert_message(conversation_id, author_id, None, Some(attachment_id))
            .await
    }

    /// Grava a mensagem (já conferida) e avisa quem participa da conversa.
    async fn insert_message(
        &self,
        conversation_id: ConversationId,
        author_id: UserId,
        sealed: Option<&Sealed>,
        attachment: Option<AttachmentId>,
    ) -> Result<ChatMessage, String> {
        let row: MessageRow = sqlx::query_as(
            "WITH new AS (
                 INSERT INTO messages (conversation_id, author_id, sealed, attachment_id)
                 VALUES ($1, $2, $3, $4)
                 RETURNING id, conversation_id, author_id, sealed, attachment_id, sent_at
             )
             SELECT new.id, new.conversation_id, new.author_id, u.username AS author_name, new.sealed,
                    false AS edited,
                    (EXTRACT(EPOCH FROM new.sent_at) * 1000)::BIGINT AS sent_at_ms,
                    new.attachment_id, a.duration_ms, a.file_name, a.content_type, a.size_bytes
             FROM new
             JOIN users u ON u.id = new.author_id
             LEFT JOIN attachments a ON a.id = new.attachment_id",
        )
        .bind(conversation_id.0)
        .bind(author_id.0)
        .bind(sealed.map(|s| s.0.as_slice()))
        .bind(attachment.map(|id| id.0))
        .fetch_one(&self.db)
        .await
        .map_err(db_error)?;
        let message = ChatMessage::from(row);

        let recipients = self.member_ids(conversation_id).await?;
        self.emit(
            recipients,
            ServerMessage::NewMessage {
                message: message.clone(),
            },
        );
        Ok(message)
    }

    /// Troca o texto (cifrado) de uma mensagem de `author`. Só quem mandou
    /// edita, e só mensagem de texto: áudio e arquivo não têm `sealed`. Quem
    /// participa da conversa recebe a mensagem inteira de novo, marcada.
    pub async fn edit_message(
        &self,
        conversation_id: ConversationId,
        author_id: UserId,
        message_id: MessageId,
        sealed: &Sealed,
    ) -> Result<ChatMessage, String> {
        if sealed.0.is_empty() {
            return Err("A mensagem está vazia.".into());
        }
        if sealed.0.len() > MAX_SEALED_BYTES {
            return Err("A mensagem é grande demais.".into());
        }
        if !self.is_member(author_id, conversation_id).await? {
            return Err("Essa conversa não existe.".into());
        }
        let row: Option<MessageRow> = sqlx::query_as(
            "WITH changed AS (
                 UPDATE messages SET sealed = $1, edited_at = now()
                 WHERE id = $2 AND conversation_id = $3 AND author_id = $4 AND sealed IS NOT NULL
                 RETURNING id, conversation_id, author_id, sealed, attachment_id, sent_at
             )
             SELECT changed.id, changed.conversation_id, changed.author_id, u.username AS author_name,
                    changed.sealed, true AS edited,
                    (EXTRACT(EPOCH FROM changed.sent_at) * 1000)::BIGINT AS sent_at_ms,
                    changed.attachment_id, a.duration_ms, a.file_name, a.content_type, a.size_bytes
             FROM changed
             JOIN users u ON u.id = changed.author_id
             LEFT JOIN attachments a ON a.id = changed.attachment_id",
        )
        .bind(sealed.0.as_slice())
        .bind(message_id.0)
        .bind(conversation_id.0)
        .bind(author_id.0)
        .fetch_optional(&self.db)
        .await
        .map_err(db_error)?;
        let Some(row) = row else {
            return Err("Só dá para editar uma mensagem de texto sua.".into());
        };
        let message = ChatMessage::from(row);
        let recipients = self.member_ids(conversation_id).await?;
        self.emit(
            recipients,
            ServerMessage::MessageEdited {
                message: message.clone(),
            },
        );
        Ok(message)
    }

    /// Apaga uma mensagem de `author` para todo mundo. Depois manda a cada
    /// membro a linha da conversa de novo: se era a última mensagem, a
    /// prévia da lista muda.
    pub async fn delete_message(
        &self,
        conversation_id: ConversationId,
        author_id: UserId,
        message_id: MessageId,
    ) -> Result<(), String> {
        if !self.is_member(author_id, conversation_id).await? {
            return Err("Essa conversa não existe.".into());
        }
        let deleted = sqlx::query(
            "DELETE FROM messages WHERE id = $1 AND conversation_id = $2 AND author_id = $3",
        )
        .bind(message_id.0)
        .bind(conversation_id.0)
        .bind(author_id.0)
        .execute(&self.db)
        .await
        .map_err(db_error)?
        .rows_affected();
        if deleted == 0 {
            return Err("Só dá para apagar uma mensagem sua.".into());
        }
        let recipients = self.member_ids(conversation_id).await?;
        self.emit(
            recipients.clone(),
            ServerMessage::MessageDeleted {
                conversation_id,
                message_id,
            },
        );
        for member in recipients {
            if let Ok(Some(conversation)) = self.summary(member, conversation_id).await {
                self.emit(
                    vec![member],
                    ServerMessage::ConversationUpdated { conversation },
                );
            }
        }
        Ok(())
    }

    /// Abre a conversa direta entre `user` e a pessoa com esse usuário,
    /// criando na primeira vez. Quando cria, a outra pessoa recebe a conversa
    /// na lista ao vivo.
    pub async fn open_direct(
        &self,
        user: UserId,
        username: &str,
    ) -> Result<ConversationSummary, String> {
        const NOBODY: &str = "Ninguém com esse usuário.";
        let username = normalize_username(username).map_err(|_| NOBODY.to_string())?;
        let other: Option<(Uuid,)> =
            sqlx::query_as("SELECT id FROM users WHERE lower(username) = $1")
                .bind(&username)
                .fetch_optional(&self.db)
                .await
                .map_err(db_error)?;
        let other = UserId(other.ok_or(NOBODY)?.0);
        if other == user {
            return Err("Essa é a sua conta; escolha outra pessoa.".into());
        }

        let (low, high) = if user.0 < other.0 {
            (user, other)
        } else {
            (other, user)
        };
        let (id, created) = match self.find_direct(low, high).await? {
            Some(id) => (id, false),
            None => match self.create_direct(low, high).await? {
                Some(id) => (id, true),
                // Os dois abriram ao mesmo tempo e o outro ganhou: usa a dele.
                None => (
                    self.find_direct(low, high)
                        .await?
                        .ok_or("Erro no servidor, tente de novo.")?,
                    false,
                ),
            },
        };

        if created {
            if let Some(conversation) = self.summary(other, id).await? {
                let _ = self.events.send(Event {
                    recipients: vec![other],
                    devices: None,
                    message: ServerMessage::ConversationAdded { conversation },
                });
            }
            // Alguém online cria o grupo MLS da conversa nova.
            self.announce_group(id).await?;
        }
        self.summary(user, id)
            .await?
            .ok_or_else(|| "Erro no servidor, tente de novo.".into())
    }

    async fn find_direct(
        &self,
        low: UserId,
        high: UserId,
    ) -> Result<Option<ConversationId>, String> {
        let found: Option<(Uuid,)> = sqlx::query_as(
            "SELECT conversation_id FROM direct_conversations
             WHERE user_low = $1 AND user_high = $2",
        )
        .bind(low.0)
        .bind(high.0)
        .fetch_optional(&self.db)
        .await
        .map_err(db_error)?;
        Ok(found.map(|(id,)| ConversationId(id)))
    }

    /// Cria a conversa e põe os dois nela, tudo ou nada. `None` quando outra
    /// conexão criou a mesma conversa um instante antes.
    async fn create_direct(
        &self,
        low: UserId,
        high: UserId,
    ) -> Result<Option<ConversationId>, String> {
        let mut tx = self.db.begin().await.map_err(db_error)?;
        // O nome fica vazio: a lista mostra o nome da outra pessoa.
        let (id,): (Uuid,) = sqlx::query_as(
            "INSERT INTO conversations (name, kind) VALUES ('', 'direct') RETURNING id",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        let inserted = sqlx::query(
            "INSERT INTO direct_conversations (user_low, user_high, conversation_id)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(low.0)
        .bind(high.0)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        if inserted.rows_affected() == 0 {
            // Desfaz a conversa criada à toa.
            return Ok(None);
        }
        let id = ConversationId(id);
        for user in [low, high] {
            add_member(&mut tx, id, user).await.map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)?;
        Ok(Some(id))
    }

    /// Quem participa da conversa agora.
    pub(crate) async fn member_ids(&self, id: ConversationId) -> Result<Vec<UserId>, String> {
        let rows: Vec<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM conversation_members WHERE conversation_id = $1")
                .bind(id.0)
                .fetch_all(&self.db)
                .await
                .map_err(db_error)?;
        Ok(rows.into_iter().map(|(id,)| UserId(id)).collect())
    }

    pub(crate) async fn is_member(&self, user: UserId, id: ConversationId) -> Result<bool, String> {
        let (member,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (
                 SELECT 1 FROM conversation_members WHERE conversation_id = $1 AND user_id = $2
             )",
        )
        .bind(id.0)
        .bind(user.0)
        .fetch_one(&self.db)
        .await
        .map_err(db_error)?;
        Ok(member)
    }
}

/// Coloca o usuário numa conversa; não faz nada se ele já estiver nela.
pub(crate) async fn add_member(
    conn: &mut sqlx::PgConnection,
    conversation: ConversationId,
    user: UserId,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO conversation_members (conversation_id, user_id) VALUES ($1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(conversation.0)
    .bind(user.0)
    .execute(conn)
    .await?;
    Ok(())
}
