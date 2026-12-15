-- Criptografia pela chave da conta (15/12/2026), no lugar do MLS por
-- aparelho: qualquer aparelho que entra com a senha lê todo o histórico.
-- O servidor guarda só bytes trancados (ver crates/crypto/src/account.rs).
-- As tabelas do MLS ficam, para os apps antigos até eles se atualizarem.

-- A chave da conta trancada pela senha (com o sal do Argon2) e o par X25519
-- da conta (a parte pública aberta, a secreta trancada pela chave da conta).
CREATE TABLE account_keys (
    user_id UUID PRIMARY KEY REFERENCES users (id) ON DELETE CASCADE,
    salt BYTEA NOT NULL,
    wrapped BYTEA NOT NULL,
    public BYTEA NOT NULL,
    secret BYTEA NOT NULL
);

-- A chave de cada conversa, trancada para cada membro.
CREATE TABLE conversation_keys (
    conversation_id UUID NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    sealed BYTEA NOT NULL,
    PRIMARY KEY (conversation_id, user_id)
);
CREATE INDEX conversation_keys_user ON conversation_keys (user_id);
