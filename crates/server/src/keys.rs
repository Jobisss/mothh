//! Chave da conta e chaves das conversas (desde 15/12/2026; ver
//! `crypto::account`). O servidor guarda e repassa bytes trancados; o que
//! ele decide é quem ainda não tem a chave de uma conversa e quem pode
//! entregar (`KeyNeeded`).

use std::collections::HashSet;

use protocol::{
    AccountKeys, ConversationId, ConversationKey, MAX_KEY_BYTES, Sealed, ServerMessage, UserId,
};
use uuid::Uuid;

use crate::state::{AppState, db_error};

fn check(keys: &AccountKeys) -> Result<(), String> {
    let parts = [&keys.salt, &keys.wrapped, &keys.public, &keys.secret];
    if parts
        .iter()
        .any(|p| p.0.is_empty() || p.0.len() > MAX_KEY_BYTES)
    {
        return Err("Chave da conta inválida.".into());
    }
    Ok(())
}

type Row = (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);

fn from_row((salt, wrapped, public, secret): Row) -> AccountKeys {
    AccountKeys {
        salt: Sealed(salt),
        wrapped: Sealed(wrapped),
        public: Sealed(public),
        secret: Sealed(secret),
    }
}

impl AppState {
    /// A chave da conta guardada, se houver.
    pub async fn account_keys(&self, user: UserId) -> Result<Option<AccountKeys>, String> {
        let row: Option<Row> = sqlx::query_as(
            "SELECT salt, wrapped, public, secret FROM account_keys WHERE user_id = $1",
        )
        .bind(user.0)
        .fetch_optional(&self.db)
        .await
        .map_err(db_error)?;
        Ok(row.map(from_row))
    }

    /// Guarda a chave da conta. Sem `replace`, a primeira que chegar fica
    /// (dois aparelhos criando ao mesmo tempo). Com `replace`, troca e
    /// apaga as chaves das conversas desta conta, que os outros membros
    /// entregam de novo para a chave nova.
    pub async fn set_account_keys(
        &self,
        user: UserId,
        keys: &AccountKeys,
        replace: bool,
    ) -> Result<ServerMessage, String> {
        check(keys)?;
        let mut tx = self.db.begin().await.map_err(db_error)?;
        if replace {
            sqlx::query("DELETE FROM account_keys WHERE user_id = $1")
                .bind(user.0)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            sqlx::query("DELETE FROM conversation_keys WHERE user_id = $1")
                .bind(user.0)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
        }
        sqlx::query(
            "INSERT INTO account_keys (user_id, salt, wrapped, public, secret)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (user_id) DO NOTHING",
        )
        .bind(user.0)
        .bind(&keys.salt.0)
        .bind(&keys.wrapped.0)
        .bind(&keys.public.0)
        .bind(&keys.secret.0)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        if replace {
            tracing::info!(user = %user.0, "chaves: conta com chave nova; as conversas vão ser entregues de novo");
        }
        let stored = self
            .account_keys(user)
            .await?
            .ok_or("Chave da conta sumiu.")?;
        self.announce_keys_of(user).await?;
        Ok(ServerMessage::AccountKeys { keys: stored })
    }

    /// A senha mudou: a mesma chave, trancada pela senha nova. Só troca se
    /// for a mesma conta (a mesma chave pública).
    pub(crate) async fn rewrap_account_keys(
        &self,
        user: UserId,
        keys: &AccountKeys,
    ) -> Result<(), String> {
        check(keys)?;
        sqlx::query(
            "UPDATE account_keys SET salt = $2, wrapped = $3, secret = $5
             WHERE user_id = $1 AND public = $4",
        )
        .bind(user.0)
        .bind(&keys.salt.0)
        .bind(&keys.wrapped.0)
        .bind(&keys.public.0)
        .bind(&keys.secret.0)
        .execute(&self.db)
        .await
        .map_err(db_error)?;
        Ok(())
    }

    /// A senha foi recuperada por e-mail: a chave antiga não abre mais com
    /// ela. O próximo login cria outra e os membros entregam as conversas.
    pub(crate) async fn forget_account_keys(&self, user: UserId) -> Result<(), String> {
        for table in ["account_keys", "conversation_keys"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE user_id = $1"))
                .bind(user.0)
                .execute(&self.db)
                .await
                .map_err(db_error)?;
        }
        Ok(())
    }

    /// As chaves das conversas desta conta (logo depois do `Welcome`).
    pub async fn conversation_keys(&self, user: UserId) -> Result<ServerMessage, String> {
        let rows: Vec<(Uuid, Vec<u8>)> = sqlx::query_as(
            "SELECT k.conversation_id, k.sealed FROM conversation_keys k
             JOIN conversation_members m
               ON m.conversation_id = k.conversation_id AND m.user_id = k.user_id
             WHERE k.user_id = $1",
        )
        .bind(user.0)
        .fetch_all(&self.db)
        .await
        .map_err(db_error)?;
        Ok(ServerMessage::ConversationKeys {
            keys: rows
                .into_iter()
                .map(|(id, sealed)| ConversationKey {
                    conversation_id: ConversationId(id),
                    sealed: Sealed(sealed),
                })
                .collect(),
        })
    }

    /// Entrega a chave da conversa a `to`. A primeira chave de uma conversa
    /// só pode ser entregue a si mesmo (quem cria); quem já tem não recebe
    /// outra.
    pub async fn share_conversation_key(
        &self,
        by: UserId,
        id: ConversationId,
        to: UserId,
        sealed: &Sealed,
    ) -> Result<(), String> {
        if sealed.0.is_empty() || sealed.0.len() > MAX_KEY_BYTES {
            return Err("Chave da conversa inválida.".into());
        }
        let mut tx = self.db.begin().await.map_err(db_error)?;
        // Trava a conversa: duas pessoas criando a chave passam uma de cada vez.
        sqlx::query("SELECT id FROM conversations WHERE id = $1 FOR UPDATE")
            .bind(id.0)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        let members: Vec<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM conversation_members WHERE conversation_id = $1")
                .bind(id.0)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_error)?;
        let members: HashSet<Uuid> = members.into_iter().map(|(u,)| u).collect();
        if !members.contains(&by.0) || !members.contains(&to.0) {
            return Err("Essa conversa não existe.".into());
        }
        let holders: Vec<(Uuid,)> =
            sqlx::query_as("SELECT user_id FROM conversation_keys WHERE conversation_id = $1")
                .bind(id.0)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_error)?;
        let holders: HashSet<Uuid> = holders
            .into_iter()
            .map(|(u,)| u)
            .filter(|u| members.contains(u))
            .collect();
        let accepted = !holders.contains(&to.0)
            && if holders.is_empty() {
                by == to
            } else {
                holders.contains(&by.0)
            };
        if accepted {
            sqlx::query(
                "INSERT INTO conversation_keys (conversation_id, user_id, sealed)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (conversation_id, user_id) DO UPDATE SET sealed = EXCLUDED.sealed",
            )
            .bind(id.0)
            .bind(to.0)
            .bind(&sealed.0)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?;
        }
        tx.commit().await.map_err(db_error)?;
        if accepted {
            self.emit(
                vec![to],
                ServerMessage::ConversationKeys {
                    keys: vec![ConversationKey {
                        conversation_id: id,
                        sealed: sealed.clone(),
                    }],
                },
            );
            self.announce_keys(id).await?;
        }
        Ok(())
    }

    pub(crate) async fn announce_keys_of(&self, user: UserId) -> Result<(), String> {
        let rows: Vec<(Uuid,)> =
            sqlx::query_as("SELECT conversation_id FROM conversation_members WHERE user_id = $1")
                .bind(user.0)
                .fetch_all(&self.db)
                .await
                .map_err(db_error)?;
        for (id,) in rows {
            self.announce_keys(ConversationId(id)).await?;
        }
        Ok(())
    }

    /// Quem da conversa ainda não tem a chave: pede a quem tem que entregue
    /// (ou, se ninguém tem, a cada um que crie). Quem saiu perde a chave
    /// guardada aqui.
    pub(crate) async fn announce_keys(&self, id: ConversationId) -> Result<(), String> {
        sqlx::query(
            "DELETE FROM conversation_keys k WHERE k.conversation_id = $1 AND NOT EXISTS (
                 SELECT 1 FROM conversation_members m
                 WHERE m.conversation_id = k.conversation_id AND m.user_id = k.user_id
             )",
        )
        .bind(id.0)
        .execute(&self.db)
        .await
        .map_err(db_error)?;
        // Membros com chave da conta, e se já têm a da conversa.
        let rows: Vec<(Uuid, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT m.user_id, a.public, k.user_id IS NOT NULL
             FROM conversation_members m
             JOIN account_keys a ON a.user_id = m.user_id
             LEFT JOIN conversation_keys k
               ON k.conversation_id = m.conversation_id AND k.user_id = m.user_id
             WHERE m.conversation_id = $1",
        )
        .bind(id.0)
        .fetch_all(&self.db)
        .await
        .map_err(db_error)?;
        let holders: Vec<UserId> = rows
            .iter()
            .filter(|(_, _, has)| *has)
            .map(|(u, _, _)| UserId(*u))
            .collect();
        for (user, public, has) in rows {
            if has {
                continue;
            }
            let user = UserId(user);
            let to = if holders.is_empty() {
                vec![user]
            } else {
                holders.clone()
            };
            self.emit(
                to,
                ServerMessage::KeyNeeded {
                    conversation_id: id,
                    user_id: user,
                    public: Sealed(public),
                },
            );
        }
        Ok(())
    }
}
