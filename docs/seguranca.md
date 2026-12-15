# Segurança e criptografia

Mensagens, anexos, áudio, vídeo e tela são cifrados ponta a ponta. O servidor e o LiveKit repassam bytes que não conseguem ler.


| Camada | Protocolo | Por quê |
| --- | --- | --- |
| Mensagens de grupo e 1:1 | MLS (RFC 9420) via OpenMLS | Feito para grupos; troca de chave cresce em log(n). Uma conversa 1:1 é um grupo de dois, então há um protocolo só |
| Mídia ao vivo | Cifra por quadro do LiveKit (AES-GCM, da família do SFrame, RFC 9605), com chave derivada do grupo MLS | Cifra cada quadro antes de chegar ao SFU |
| Transporte | TLS 1.3 e DTLS-SRTP | Protege contra quem está na rede |
| Anexos e mensagens de áudio | Chave aleatória por arquivo, enviada dentro da mensagem MLS | O armazenamento só vê bytes cifrados |

## Como está hoje (F2-07)

A crate `crates/crypto` embrulha o OpenMLS 0.9 e é a única que fala com ele. Nada de criptografia feita à mão: o MLS vem do OpenMLS, a cifra do arquivo de estado é ChaCha20-Poly1305 da RustCrypto e o cofre é o do sistema (crate `keyring`).

- **`Identity`** é a pessoa neste aparelho. A chave de assinatura (Ed25519) e a chave que cifra o arquivo de estado ficam no cofre do sistema: Credential Manager no Windows, Keychain no macOS, Secret Service no Linux. O estado dos grupos (árvores, segredos de época, pacotes de chaves ainda não usados) fica num arquivo cifrado na pasta de configuração, salvo por `Identity::save`.
- **`Group`** é um grupo MLS com a suíte obrigatória do RFC 9420 (X25519, AES-128-GCM, SHA-256, Ed25519). `add` recebe pacotes de chaves e devolve um *commit* para quem já está e um *welcome* para quem entra; `remove` troca as chaves e devolve o commit; `encrypt` e `receive` cuidam das mensagens. O servidor só repassa bytes.
- Os testes em `crates/crypto/tests/grupo.rs` cobrem entrar, sair, cifrar, decifrar, reabrir o app com o estado salvo e, principalmente, que quem foi removido não decifra mais nada.

## Mensagens de texto (F2-08)

O texto sai do app cifrado e a tabela `messages` só tem bytes (`sealed`). O servidor entrega pacotes de chaves, commits (em ordem de época) e welcomes, e diz em cada `GroupState` quem falta pôr ou tirar do grupo MLS e quem deve fazer isso. Do lado do app, tudo fica em `crates/client/src/e2ee.rs`. Detalhes e limites na [decisão 0011](decisoes/0011-mensagens-cifradas-com-mls.md). Testes: `crates/server/tests/mls.rs` (servidor com o MLS de verdade) e os do `e2ee.rs`.

### Quando a troca de chaves para

Só um membro online por vez (o `committer`, o de menor id) muda o grupo MLS. Se ele não agir em 20 segundos (app travado, PC que dormiu com a conexão ainda aberta), o servidor passa a vez ao próximo online na próxima vez que alguém pedir o estado do grupo; o app pede (`NudgeGroup`) a cada 15 segundos enquanto tiver mensagem esperando. Conexão sem nenhum quadro por 90 segundos é derrubada, para a pessoa deixar de contar como online.

## Mídia (F2-09)

Voz, câmera e tela saem cifradas do app (`crates/client/src/sframe.rs`). Quem cifra é o `FrameCryptor` do WebRTC, ligado pelo SDK do LiveKit (`RoomOptions::encryption`): AES-GCM em cada quadro, com o índice da chave no fim do quadro. É o esquema do LiveKit, da mesma ideia do SFrame, mas não o formato byte a byte da RFC 9605; trocar por SFrame "puro" exigiria escrever o transformador de quadros à mão, e o SDK em Rust não abre esse ponto.

- **Chave**: o segredo exportado do grupo MLS da conversa com o rótulo `mothh sframe` (32 bytes), passado por HKDF. Todos do grupo chegam ao mesmo segredo, então a sala usa uma chave só.
- **Troca de chave**: cada época MLS ocupa uma posição de um anel de 16 (`época % 16`). Quando o grupo muda, o app recebe a chave nova (`CallHandle::set_key`) e passa a cifrar com ela; quem recebe ainda guarda as anteriores, para os quadros que já estavam no caminho. Quem saiu do grupo não tem a chave nova e para de ouvir.
- **Sem chave, sem chamada**: a chamada só abre com a cifra ligada; não existe chamada sem cifra.
- **Teste**: `livekit_so_ve_quadros_cifrados` (em `sframe.rs`, roda com um LiveKit de verdade) publica um tom de 440 Hz cifrado. Quem tem a chave ouve o tom; quem entra na sala sem cifra recebe os bytes como o LiveKit repassou e não ouve nada; quem tem a chave errada também não; e depois da troca de época quem só conhece a chave nova ouve.

## Conta e recuperação de senha (V6-04)

O e-mail fica em claro no banco, com índice único sem diferenciar maiúsculas. O código de recuperação tem seis dígitos; o banco guarda só o sha256, por 15 minutos e cinco erros, e o mesmo limite de tentativas do login vale por e-mail para pedir e para usar o código. Pedir código para um e-mail sem conta responde igual. Trocar a senha pelo código derruba todas as sessões. Sem SMTP, o código vai para o log do servidor: quem lê o log consegue entrar em qualquer conta que pediu recuperação naquele intervalo, então o log de produção precisa ser tratado como segredo até o envio por e-mail existir.

## Vários aparelhos na mesma conta

Cada instalação do app que entra numa conta é um aparelho (tabela `devices`), e cada aparelho é um membro próprio dos grupos MLS, com credencial `conta:aparelho` e chaves próprias. O que um aparelho manda, os outros da mesma conta decifram como a mensagem de qualquer pessoa; o app confere que a conta da credencial é a do autor.

- **Aprovação**: o primeiro aparelho da conta entra direto. Os seguintes ficam esperando, sem ver conversas nem anexos e fora dos grupos, até um aparelho já aprovado aprovar. Os dois mostram o mesmo código de seis dígitos para conferir. Isso protege contra quem só sabe a senha; não protege contra o próprio servidor, que já decide quem está em cada conversa.
- **Sem o outro aparelho**: o aparelho que espera pode entrar desconectando todos os outros. Quem roubou a senha consegue, mas o dono cai na hora e percebe.
- **Desconectar**: tirar um aparelho apaga as sessões dele, e o próximo commit de cada grupo tira a folha dele da árvore (`pending_remove`).
- **Histórico**: o aparelho novo só lê o que chegou depois de entrar nos grupos. O texto já lido continua só no aparelho que o leu (cópia local cifrada com a chave da conta, a mesma de antes dos aparelhos).
- **App antigo**: sem `Hello`, o aparelho tem o id da própria conta (o que o app antigo espera). Ao se atualizar, continua o mesmo aparelho, sem pedir aprovação.

## Chave da conta (desde 15/12/2026)

O texto e a chamada deixaram de usar o MLS por aparelho. Agora cada conversa
tem uma chave fixa, e cada membro recebe essa chave trancada para o par
X25519 da conta dele. A chave da conta fica no servidor trancada por uma
chave derivada da senha (Argon2id). Quem entra com a senha, de qualquer
aparelho, abre a conta, recebe as chaves das conversas e lê todo o
histórico. A chamada tira a chave da mídia da chave da conversa e entra na
hora. O código está em `crates/crypto/src/account.rs`,
`crates/server/src/keys.rs` e `crates/client/src/e2ee.rs`.

- O banco só tem bytes cifrados. Mas a senha passa pelo servidor no login,
  então quem controla o servidor conseguiria derivar a chave da conta. É a
  troca que foi feita para poder ler tudo de qualquer lugar.
- Aparelho novo não espera mais aprovação (`AppState::with_device_approval`
  liga de novo).
- Quem sai de uma conversa perde a chave guardada no servidor, mas a chave da
  conversa não muda. Quem guardou a chave antes de sair ainda abriria
  mensagens novas se conseguisse os bytes do banco.
- Recuperar a senha por e-mail apaga a chave da conta. O próximo login cria
  outra, e os outros membros entregam as conversas de novo. As conversas em
  que ninguém mais tem a chave ficam sem abrir.
- Mensagens do MLS antigo só aparecem no aparelho que já as tinha lido.

## Pontos de atenção

- **Verificação de identidade**: código de segurança ou QR para conferir chaves; sem isso o servidor poderia trocar chaves no meio.
- **Moderação**: com E2EE o servidor não vê conteúdo; denúncias exigem que quem denuncia envie a mensagem decifrada.
- **Perfil**: nome, foto e itens comemorativos não são E2EE, porque são vistos por quem divide uma conversa com a pessoa. O servidor confere o formato e o tamanho da foto.
