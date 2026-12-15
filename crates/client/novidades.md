# Novidades do mothh

Este arquivo vai para dentro do app: depois de uma atualização, a janela de
novidades mostra o que mudou desde a última versão que a pessoa abriu
(`src/novidades.rs`). Também dá para ver tudo em Configurações > ver novidades.

Como escrever: uma seção `## X.Y.Z` por versão, a mais nova em cima, e uma
linha `- ` por novidade, em português simples, falando com quem usa o app.
Se a release sair com outro número, é só trocar o título da seção.

## 0.6.14

- Chamada que trava ("conexão ruim" e ninguém se ouvindo) se arruma sozinha: o mothh pede o áudio de quem sumiu de novo e, se o problema for a sua conexão, sai e entra na chamada por você.

## 0.6.13

- Entrou de outro computador? Agora todas as conversas e o histórico abrem só com a sua senha, sem aprovar o aparelho no antigo.
- A chamada entra na hora, sem esperar a troca de chaves.
- Na primeira vez com esta versão o mothh pede a sua senha uma vez para abrir as conversas.

## 0.6.12

- Corrigido: se o computador desligasse na hora errada, o mothh podia perder as chaves e mostrar tudo como "[cifrada]". Agora ele se recupera sozinho.
- Abrir o mothh de novo com ele na bandeja mostra a janela que já estava aberta.

## 0.6.11

- Cada conversa guarda o que você deixou escrito: trocar de grupo não leva mais o texto junto, e o "@" sugere só quem está na conversa aberta.
- Editar uma mensagem não apaga mais o que você estava escrevendo.
- GIFs abertas em tela cheia agora animam.

## 0.6.10

- Corrigido de vez: o texto da prévia de um link não sai mais do cartão.

## 0.6.9

- Corrigido: abrir o app ou uma conversa às vezes abria sozinho no navegador o link de uma mensagem.

## 0.6.8

- Corrigido: em alguns grupos o app ficava "trocando chaves" para sempre e as mensagens não chegavam. Agora o grupo se acerta sozinho em poucos segundos.
- Corrigido: o texto da prévia de um link passava da borda do cartão e encostava na mensagem de baixo.

## 0.6.7

- A mesma conta em vários computadores: o aparelho novo é aprovado num que já está na conta, com um código de 6 dígitos. Veja em Configurações > Aparelhos.
- Links clicáveis com prévia, miniatura de vídeos do YouTube e GIFs animados no chat.
- Clicar numa @marcação abre o cartão de perfil da pessoa.
- Imagens enviadas aparecem sem moldura, no tamanho delas.

## 0.6.6

- Ponteiro dos amigos: a tela compartilhada não fica mais rosa. Agora só a marca aparece por cima da sua tela.

## 0.6.5

- Ponteiro dos amigos: ao compartilhar a tela, ligue "ponteiro dos amigos" junto do som. Quem assiste clica na sua tela (ampliada ou em tela cheia) e uma marca com o nome dele aparece por cima da sua tela de verdade, para ajudar numa tarefa. A marca vai cifrada, como o resto da chamada.
- A lista de conversas mostra quantas mensagens chegaram em cada conversa fechada, e o título da janela (e a barra de tarefas) mostra o total.
- Ao abrir uma conversa com mensagens novas, uma linha "novas" marca onde você parou de ler.
- Rolou para cima e chegou mensagem? Um botão "↓ novas" no canto leva de volta ao fim.
- O campo de cima da lista agora também busca: digite parte do nome (sem se preocupar com acento) e a lista filtra na hora. Enter continua abrindo conversa com um usuário.
- Ao abrir uma conversa, o cursor já vai para o campo de mensagem, e o campo diz para quem você está escrevendo.
- Passe o mouse numa mensagem sem horário (as seguidas da mesma pessoa) para ver a hora dela.
- Dicas, sugestões de @ e janelas aparecem suave; a gravação de áudio pisca a luz vermelha. Quem preferir tudo parado desliga em Configurações > animações.

## 0.6.4

- Novo botão de grade na chamada, ao lado do de mostrar a tela: abre todo mundo em blocos grandes, com a câmera ou a foto de cada um, quem está mutado e quem está falando. As telas compartilhadas entram no fim; clicar numa amplia.
- Fechar a janela no X não sai mais do mothh: ele fica na bandeja do Windows, perto do relógio. Clique na mariposa para abrir de novo, ou no botão direito para sair. Dá para voltar ao jeito antigo em Configurações > ficar na bandeja ao fechar.
- Em chamada, o Windows não abaixa mais o som da música, do jogo e dos vídeos. Quem quiser o jeito antigo desliga em Configurações > não abaixar os outros sons.
- As mensagens mostram a data, e dá para marcar um amigo com @ para chamar a atenção dele.
- Corrigido: numa chamada, às vezes uma pessoa parava de ouvir a outra depois que a internet piscava. O app agora confere a chave da chamada sozinho e se acerta em poucos segundos.

## 0.6.3

- Ao compartilhar a tela, a sua voz não some mais: a tela sobe mais leve e com uma versão menor junto, que vai para quem está com a internet fraca.
- Quando a internet de alguém não dá conta, o vídeo dá uma pausa antes do som parar de chegar.
- A sua câmera agora aparece para você como num espelho. Os outros continuam vendo a imagem normal.
- Tema claro nas configurações, em aparência.
- Trocar a foto ou o fundo do perfil aparece na hora.
- A fila de músicas do grupo saiu, porque não funcionava de forma confiável. A música do Spotify no perfil continua.
- Esta janela de novidades: ela abre sozinha depois de cada atualização.

## 0.6.2

- A troca de chaves da chamada não trava mais quando alguém do grupo fica parado.

## 0.6.1

- Visual mais caprichado: espaçamentos, transições e telas vazias com explicação.
- Clicar numa conversa fecha as configurações e o editor de perfil.

## 0.6.0

- Editar e apagar as suas mensagens, e selecionar texto para copiar.
- Chamada de voz e vídeo direto na conversa com uma pessoa.
- Cadastro com e-mail, "esqueci a senha" e entrar com o e-mail.
- Fontes alternativas nas configurações.

## 0.5.1

- O cartão e a página do perfil mostram a música que você está ouvindo no Spotify do Windows, com o toca-discos girando. Dá para desligar nos módulos.
- Sua foto aparece ao lado do nome nas mensagens; clicar abre o perfil.
- Imagens no chat não mostram mais o nome do arquivo em cima.

## 0.4.0

- Clique no nome ou na foto de alguém para ver um cartão com foto, fundo, de onde é e um pedaço do "sobre mim".
- Página de perfil completa, como na Steam: fundo, foto grande, arte em destaque e "sobre mim". Foto, fundo e artes podem ser GIF.
- Para editar o seu, clique em "editar" no seu cartão.

## 0.3.10

- Na tela cheia, o botão da carinha mostra a câmera ou a foto de cada amigo da chamada.
- Modo overlay: uma janelinha por cima de tudo com quem está na chamada, o microfone e mensagens rápidas.

## 0.3.9

- Barrinhas de conexão no canto da foto de cada pessoa na chamada, e o seu ping ao lado.
- Quem está mutado ganha um microfone cortado em vermelho.
- Voz com mais qualidade, que baixa sozinha se a rede apertar.

## 0.3.8

- Fones Bluetooth que ficavam mudos na chamada agora tocam, e trocar de fone no meio da chamada funciona.
- A redução de ruído ganhou um controle de 0 a 100% nas configurações.

## 0.3.7

- O volume de cada pessoa acima de 100% ficou bem mais forte, bom para quem fala baixo.

## 0.3.6

- A mariposa na abertura: o app procura atualização ao abrir e instala sozinho. Também tem o botão "buscar atualização" nas configurações.
- Clique na sua foto no rodapé para trocar foto, nome e senha.
- Dá para ver quem está na chamada pela lista, sem entrar.

## 0.3.5

- Cada pessoa aparece com a foto de perfil na chamada, e a borda cresce no ritmo da voz.

## 0.3.4

- Ctrl+V deixa a imagem esperando: escreva e aperte Enter para mandar junto.
- Clique numa imagem do chat para ampliar, dar zoom e arrastar.

## 0.3.3

- O mothh passou a se atualizar sozinho.
- Redução de ruído do microfone: tira ventilador, teclado e barulho de fundo.
- Ctrl+V no chat cola prints e imagens.
- Um toque curto quando alguém entra ou sai da chamada.
- A tela compartilhada só chega para quem clicou em assistir, economizando internet.

## 0.3.0

- Mensagens e chamadas cifradas de ponta a ponta: ninguém no servidor consegue ler ou ouvir.
- Câmera e tela a 30 quadros por segundo.
- Escolher microfone, saída de áudio e câmera nas configurações.
- Compartilhar a tela com o som junto (Windows).

## 0.2.0

- Compartilhar a tela ou uma janela na chamada.
- Clique numa câmera ou tela para ampliar.

## 0.1.0

- Primeira versão: conversas e grupos com mensagens, áudio, imagens e arquivos.
- Chamada de voz e câmera nos grupos.
- Visual preto e branco, fonte pixel e fundo em dither.
