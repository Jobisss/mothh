//! Chave da conta e chaves das conversas (15/12/2026): o servidor guarda a
//! chave da conta trancada pela senha, pede a quem tem a chave de uma
//! conversa que entregue a quem não tem, e uma conta entrando de outro
//! lugar recebe tudo de volta. Os clientes daqui usam `crypto::account`.

use std::time::Duration;

use crypto::account::{self, Account, AccountBundle};
use futures_util::{SinkExt, StreamExt};
use protocol::{AccountKeys, ClientMessage, ConversationId, Sealed, ServerMessage, UserId};
use server::{AppState, app};
use sqlx::PgPool;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const PASSWORD: &str = "senha-boa-123";

async fn start_server(pool: PgPool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app(AppState::new(pool)))
            .await
            .unwrap();
    });
    format!("ws://{addr}/ws")
}

async fn send(socket: &mut Socket, msg: &ClientMessage) {
    let json = serde_json::to_string(msg).unwrap();
    socket.send(Message::Text(json.into())).await.unwrap();
}

async fn recv(socket: &mut Socket) -> ServerMessage {
    loop {
        if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

async fn wait<T>(socket: &mut Socket, mut pick: impl FnMut(ServerMessage) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(found) = pick(recv(socket).await) {
                return found;
            }
        }
    })
    .await
    .expect("a mensagem esperada não chegou")
}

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

struct Person {
    socket: Socket,
    id: UserId,
    account: Account,
}

impl Person {
    /// Cria a conta e a chave dela, como o app no primeiro login.
    async fn register(url: &str, username: &str) -> Self {
        let (mut socket, _) = connect_async(url).await.unwrap();
        send(
            &mut socket,
            &ClientMessage::Register {
                username: username.into(),
                password: PASSWORD.into(),
                email: Some(format!("{username}@teste.com")),
            },
        )
        .await;
        let (id, stored) = wait(&mut socket, |m| match m {
            ServerMessage::Welcome {
                user_id,
                account_keys,
                account_keys_supported,
                ..
            } => {
                assert!(account_keys_supported);
                Some((user_id, account_keys))
            }
            _ => None,
        })
        .await;
        assert!(stored.is_none(), "conta nova ainda não tem chave");
        let (account, bundle) = Account::create(PASSWORD).unwrap();
        send(
            &mut socket,
            &ClientMessage::SetAccountKeys {
                keys: keys_of(bundle),
                replace: false,
            },
        )
        .await;
        let stored = wait(&mut socket, |m| match m {
            ServerMessage::AccountKeys { keys } => Some(keys),
            _ => None,
        })
        .await;
        assert_eq!(stored.public.0, account.public().to_vec());
        Self {
            socket,
            id,
            account,
        }
    }

    /// Responde aos `KeyNeeded` até receber a chave da conversa.
    async fn serve_keys_until_own(&mut self, conversation: ConversationId) -> account::Key {
        let mut own: Option<account::Key> = None;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match recv(&mut self.socket).await {
                    ServerMessage::KeyNeeded {
                        conversation_id,
                        user_id,
                        public,
                    } if conversation_id == conversation => {
                        let key = match own {
                            Some(key) => key,
                            None if user_id == self.id => account::new_key().unwrap(),
                            None => continue,
                        };
                        let sealed =
                            account::seal_to(&public.0, conversation.0.as_bytes(), &key).unwrap();
                        send(
                            &mut self.socket,
                            &ClientMessage::ShareConversationKey {
                                conversation_id,
                                user_id,
                                sealed: Sealed(sealed),
                            },
                        )
                        .await;
                    }
                    ServerMessage::ConversationKeys { keys } => {
                        if let Some(k) = keys.iter().find(|k| k.conversation_id == conversation) {
                            let key = self
                                .account
                                .open_conversation_key(conversation.0.as_bytes(), &k.sealed.0)
                                .unwrap();
                            own = Some(key);
                            return key;
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("a chave da conversa não chegou")
    }

    /// Entrega a chave a quem pedir, até `user` estar servido.
    async fn share_with(&mut self, conversation: ConversationId, key: &account::Key, user: UserId) {
        let public = wait(&mut self.socket, |m| match m {
            ServerMessage::KeyNeeded {
                conversation_id,
                user_id,
                public,
            } if conversation_id == conversation && user_id == user => Some(public),
            _ => None,
        })
        .await;
        let sealed = account::seal_to(&public.0, conversation.0.as_bytes(), key).unwrap();
        send(
            &mut self.socket,
            &ClientMessage::ShareConversationKey {
                conversation_id: conversation,
                user_id: user,
                sealed: Sealed(sealed),
            },
        )
        .await;
    }
}

#[sqlx::test]
async fn chave_da_conversa_chega_a_todos_e_outro_lugar_le_com_a_senha(pool: PgPool) {
    let url = start_server(pool.clone()).await;
    let mut ana = Person::register(&url, "ana").await;
    let mut bia = Person::register(&url, "bia").await;

    send(
        &mut ana.socket,
        &ClientMessage::CreateGroup {
            name: "turma".into(),
        },
    )
    .await;
    let group = wait(&mut ana.socket, |m| match m {
        ServerMessage::GroupCreated { conversation } => Some(conversation.id),
        _ => None,
    })
    .await;
    // Ninguém tem a chave: Ana cria (entrega a si mesma).
    let key = ana.serve_keys_until_own(group).await;

    send(
        &mut ana.socket,
        &ClientMessage::InviteToGroup {
            conversation_id: group,
            username: "bia".into(),
        },
    )
    .await;
    ana.share_with(group, &key, bia.id).await;
    let at_bia = bia.serve_keys_until_own(group).await;
    assert_eq!(at_bia, key);

    // Bia tenta criar outra chave para si: já tem, nada muda.
    let other = account::new_key().unwrap();
    let sealed = account::seal_to(&bia.account.public(), group.0.as_bytes(), &other).unwrap();
    send(
        &mut bia.socket,
        &ClientMessage::ShareConversationKey {
            conversation_id: group,
            user_id: bia.id,
            sealed: Sealed(sealed.clone()),
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (stored,): (Vec<u8>,) = sqlx::query_as(
        "SELECT sealed FROM conversation_keys WHERE conversation_id = $1 AND user_id = $2",
    )
    .bind(group.0)
    .bind(bia.id.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_ne!(stored, sealed);

    // Bia entra de outro lugar, só com a senha: abre a conta e a conversa.
    let (mut other_pc, _) = connect_async(&url).await.unwrap();
    send(
        &mut other_pc,
        &ClientMessage::Login {
            username: "bia".into(),
            password: PASSWORD.into(),
        },
    )
    .await;
    let stored = wait(&mut other_pc, |m| match m {
        ServerMessage::Welcome { account_keys, .. } => account_keys,
        _ => None,
    })
    .await;
    let account = Account::unlock(PASSWORD, &bundle_of(&stored)).unwrap();
    let sealed = wait(&mut other_pc, |m| match m {
        ServerMessage::ConversationKeys { keys } => keys
            .into_iter()
            .find(|k| k.conversation_id == group)
            .map(|k| k.sealed),
        _ => None,
    })
    .await;
    assert_eq!(
        account
            .open_conversation_key(group.0.as_bytes(), &sealed.0)
            .unwrap(),
        key
    );

    // Bia sai do grupo: a chave dela some do servidor.
    send(
        &mut bia.socket,
        &ClientMessage::LeaveGroup {
            conversation_id: group,
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (left,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM conversation_keys WHERE conversation_id = $1 AND user_id = $2",
    )
    .bind(group.0)
    .bind(bia.id.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
}

/// Sair e entrar de novo sem fechar o app (o app pede a senha assim na
/// primeira vez com a chave da conta): o `Hello` do começo da conexão
/// continua valendo, e o login cai no mesmo aparelho.
#[sqlx::test]
async fn sair_e_entrar_de_novo_na_mesma_conexao(pool: PgPool) {
    let url = start_server(pool).await;
    let (mut socket, _) = connect_async(&url).await.unwrap();
    let install = uuid::Uuid::new_v4();
    send(
        &mut socket,
        &ClientMessage::Hello {
            install,
            name: "pc".into(),
        },
    )
    .await;
    send(
        &mut socket,
        &ClientMessage::Register {
            username: "jobiss".into(),
            password: PASSWORD.into(),
            email: Some("j@teste.com".into()),
        },
    )
    .await;
    let first = wait(&mut socket, |m| match m {
        ServerMessage::Welcome { device_id, .. } => Some(device_id),
        _ => None,
    })
    .await;
    send(&mut socket, &ClientMessage::Logout).await;
    send(
        &mut socket,
        &ClientMessage::Login {
            username: "jobiss".into(),
            password: PASSWORD.into(),
        },
    )
    .await;
    let again = wait(&mut socket, |m| match m {
        ServerMessage::Welcome { device_id, .. } => Some(device_id),
        ServerMessage::AuthError { reason } => panic!("{reason}"),
        _ => None,
    })
    .await;
    assert_eq!(first, again);
}
