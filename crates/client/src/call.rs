//! Chamada de voz pelo LiveKit.
//!
//! O servidor do mothh só entrega o token (`CallToken`); a voz vai direto do
//! app para o LiveKit. O microfone e o alto-falante ficam com o próprio
//! WebRTC (`PlatformAudio`), que já faz cancelamento de eco, redução de
//! ruído e ganho automático, e toca sozinho o áudio de quem está na sala.
//!
//! A chamada roda numa tarefa Tokio própria. A rede manda ordens por um
//! `CallHandle` e fica sabendo do resultado pelo canal de comandos
//! (`Command::CallJoined`, `Command::CallPeople`, `Command::CallEnded` e
//! `Command::CameraFailed`).
//!
//! Quem está falando sai do nível de áudio medido aqui no app (`levels.rs`):
//! um medidor por faixa de voz recebida, alimentado na hora em que o som vai
//! para o alto-falante, e o microfone no desvio da redução de ruído. Assim o
//! destaque anda junto com a voz. O aviso do LiveKit (`ActiveSpeakersChanged`,
//! medido no servidor dele, com atraso) só vale para quem ainda não tem
//! medição aqui. Para o destaque não piscar nas pausas entre palavras, quem
//! para de falar fica destacado mais um pouco (`HOLD`).
//!
//! A câmera (F2-05) e a tela compartilhada (F2-06) são faixas de vídeo
//! publicadas só enquanto estão ligadas; a captura da câmera e os tiles na
//! tela ficam em `video.rs`, a captura da tela em `screen.rs`. O som da
//! tela, quando a pessoa pede, é outra faixa (`share_audio.rs`).
//!
//! O volume de cada pessoa (a voz e o som da tela, `volume.rs`) é posto em
//! cada faixa de áudio quando ela chega e de novo quando alguém mexe.
//!
//! O microfone, a saída de áudio e a câmera são os escolhidos nas
//! configurações (`devices.rs`); trocar no meio da chamada vale na hora.
//!
//! Tudo o que sai (voz, câmera, tela e som da tela) vai cifrado ponta a
//! ponta (F2-09, `sframe.rs`): sem a chave a chamada nem começa.
//!
//! Banda: ninguém baixa nada que não pediu. A voz e as câmeras chegam
//! sozinhas; a tela de alguém (com o som dela) só depois de clicar em
//! "assistir" no tile dela (`Viewing`). As câmeras vêm na camada pequena
//! (180p) e só a ampliada ou em tela cheia vem inteira. Do outro lado, o
//! LiveKit avisa quem publica quais camadas alguém está vendo (dynacast) e
//! o resto para de ser codificado e enviado: tela que ninguém assiste não
//! sobe nada para a VPS.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use livekit::options::{DegradationPreference, TrackPublishOptions};
use livekit::prelude::*;
use livekit::track::VideoQuality;
use livekit::webrtc::native::frame_cryptor::EncryptionState;
use livekit::webrtc::video_source::native::NativeVideoSource;
use livekit::webrtc::video_source::{RtcVideoSource, VideoResolution};
use livekit::webrtc::video_stream::native::NativeVideoStream;
use protocol::ConversationId;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior, interval};

use livekit::webrtc::audio_source::native::NativeAudioSource;
use livekit::webrtc::audio_source::{AudioSourceOptions, RtcAudioSource};
use livekit::webrtc::audio_stream::native::NativeAudioStream;

use crate::devices::{self, Devices};
use crate::levels;
use crate::pointer;
use crate::screen::{self, ScreenCapture};
use crate::sframe::{self, MediaKey};
use crate::share_audio::{self, SoundCapture};
use crate::video::{self, CameraCapture};
use crate::volume::{self, Volumes};
use crate::{AppWindow, Command};

/// Quanto tempo o destaque fica depois que a pessoa parou de falar. Cobre a
/// pausa entre uma palavra e outra.
const HOLD: Duration = Duration::from_millis(300);

/// De quanto em quanto tempo confere o nível de cada um e se algum destaque venceu.
const TICK: Duration = Duration::from_millis(50);

/// Uma pessoa na chamada, como a tela mostra.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallPerson {
    /// Identidade no LiveKit: o id do usuário no mothh.
    pub id: String,
    pub name: String,
    pub speaking: bool,
    /// Está mandando o som da tela, que tem volume próprio.
    pub screen_audio: bool,
    /// Microfone desligado (ou sem microfone na chamada).
    pub muted: bool,
    /// Conexão da pessoa, como o LiveKit mede: 0 sem medida, 1 caiu,
    /// 2 ruim, 3 boa, 4 ótima.
    pub quality: u8,
    /// Só na sua linha: o ping até o servidor de chamadas, em ms (0: sem medida).
    pub ping_ms: u32,
}

/// Como está a chamada de cada um, além de quem fala.
#[derive(Debug, Default)]
struct Status {
    muted: HashSet<String>,
    quality: HashMap<String, u8>,
    ping_ms: u32,
}

fn quality_code(q: ConnectionQuality) -> u8 {
    match q {
        ConnectionQuality::Lost => 1,
        ConnectionQuality::Poor => 2,
        ConnectionQuality::Good => 3,
        ConnectionQuality::Excellent => 4,
    }
}

/// Quem está falando, com o tempo extra do `HOLD` para não piscar.
#[derive(Debug, Default)]
struct Speaking {
    /// Quem o LiveKit diz que fala agora.
    active: HashSet<String>,
    /// Quem parou há pouco, e até quando continua destacado.
    until: HashMap<String, Instant>,
}

impl Speaking {
    /// Chegou a lista nova do LiveKit.
    fn update(&mut self, active: HashSet<String>, now: Instant) {
        for id in self.active.difference(&active) {
            self.until.insert(id.clone(), now + HOLD);
        }
        for id in &active {
            self.until.remove(id);
        }
        self.active = active;
    }

    /// Tira o destaque na hora (saiu da sala ou mutou).
    fn forget(&mut self, id: &str) {
        self.active.remove(id);
        self.until.remove(id);
    }

    fn is_speaking(&self, id: &str, now: Instant) -> bool {
        self.active.contains(id) || self.until.get(id).is_some_and(|&end| now < end)
    }
}

/// Medidores de nível das vozes recebidas, um por faixa. Ao sair da chamada
/// (por qualquer caminho) eles param e os níveis são esquecidos.
#[derive(Default)]
struct Meters(HashMap<String, JoinHandle<()>>);

impl Meters {
    /// Começa a medir a voz de `id` nesta faixa.
    fn start(&mut self, sid: String, id: String, track: &RemoteAudioTrack) {
        let mut stream = NativeAudioStream::new(track.rtc_track(), 48_000, 1);
        let task = tokio::spawn(async move {
            while let Some(frame) = stream.next().await {
                levels::feed(&id, &frame.data);
            }
        });
        if let Some(old) = self.0.insert(sid, task) {
            old.abort();
        }
    }

    fn stop(&mut self, sid: &str) {
        if let Some(task) = self.0.remove(sid) {
            task.abort();
        }
    }
}

impl Drop for Meters {
    fn drop(&mut self) {
        for task in self.0.values() {
            task.abort();
        }
        levels::forget(None);
        levels::set_muted(false);
    }
}

/// Quem fala agora: pelo nível medido aqui; quem ainda não tem medição
/// (o medidor não pegou, ou acabou de entrar) vai pelo aviso do LiveKit.
fn active_speakers(
    me: &str,
    names: &HashMap<String, String>,
    livekit: &HashSet<String>,
) -> HashSet<String> {
    let now = levels::snapshot();
    names
        .keys()
        .filter(|id| {
            let key = if id.as_str() == me {
                levels::ME
            } else {
                id.as_str()
            };
            let loud = now.get(key).is_some_and(|&l| l >= levels::SPEAKING);
            loud || (!levels::measured(key) && livekit.contains(id.as_str()))
        })
        .cloned()
        .collect()
}

/// Quem está na sala e quem fala. Eu primeiro, os outros por nome, para
/// ninguém trocar de lugar quando começa a falar.
fn people(
    me: &str,
    names: &HashMap<String, String>,
    speaking: &Speaking,
    screen_audio: &HashSet<String>,
    status: &Status,
    now: Instant,
) -> Vec<CallPerson> {
    let mut people: Vec<CallPerson> = names
        .iter()
        .map(|(id, name)| CallPerson {
            id: id.clone(),
            name: name.clone(),
            speaking: speaking.is_speaking(id, now),
            screen_audio: screen_audio.contains(id),
            muted: status.muted.contains(id),
            quality: status.quality.get(id).copied().unwrap_or(0),
            ping_ms: if id == me { status.ping_ms } else { 0 },
        })
        .collect();
    people.sort_by_cached_key(|p| (p.id != me, p.name.to_lowercase(), p.id.clone()));
    people
}

/// O que a pessoa quer ver na chamada: de quem está assistindo a tela e
/// quais vídeos estão ampliados ou em tela cheia. A tela mexe aqui direto
/// (sem passar pela rede) e a tarefa da chamada ouve.
pub struct Viewing {
    state: Mutex<View>,
    changed: Notify,
}

#[derive(Debug, Default, Clone)]
struct View {
    /// Pessoas de quem estamos assistindo a tela.
    screens: HashSet<String>,
    /// Tiles ampliados ou em tela cheia.
    focus: HashSet<String>,
}

static VIEWING: LazyLock<Viewing> = LazyLock::new(|| Viewing {
    state: Mutex::new(View::default()),
    changed: Notify::new(),
});

pub fn viewing() -> &'static Viewing {
    &VIEWING
}

impl Viewing {
    /// Começa ou para de assistir a tela de `person`.
    pub fn watch_screen(&self, person: &str, on: bool) {
        self.change(|view| {
            if on {
                view.screens.insert(person.to_owned());
            } else {
                view.screens.remove(person);
            }
        });
    }

    /// Os tiles ampliado e em tela cheia (vazio: nenhum).
    pub fn set_focus(&self, big: &str, full: &str) {
        self.change(|view| {
            view.focus = [big, full]
                .into_iter()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect();
        });
    }

    fn change(&self, f: impl FnOnce(&mut View)) {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        // `notify_one` guarda o aviso se a chamada não estiver esperando
        // agora: nenhum clique se perde.
        self.changed.notify_one();
    }

    fn get(&self) -> View {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Chamada nova: ninguém está sendo assistido ainda.
    fn reset(&self) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = View::default();
    }
}

/// Se baixamos uma faixa de `person`: voz e câmera sempre; a tela e o som
/// dela só de quem estamos assistindo.
fn wanted(source: TrackSource, person: &str, view: &View) -> bool {
    match source {
        TrackSource::Microphone | TrackSource::Camera => true,
        TrackSource::Screenshare | TrackSource::ScreenshareAudio => view.screens.contains(person),
        _ => false,
    }
}

/// A camada da câmera de `person`: a pequena num tile da fileira, a grande
/// quando ampliada ou em tela cheia.
fn camera_quality(person: &str, view: &View) -> VideoQuality {
    if view.focus.contains(person) {
        VideoQuality::High
    } else {
        VideoQuality::Low
    }
}

/// Assina (ou larga) cada faixa de quem está na sala conforme o que a
/// pessoa quer ver, e oferece as telas que ela ainda não assiste. Pode
/// rodar quantas vezes quiser: só mexe no que mudou.
fn sync_subscriptions(room: &Room, view: &View, ui: &slint::Weak<AppWindow>) {
    for participant in room.remote_participants().into_values() {
        let id = participant.identity().to_string();
        for publication in participant.track_publications().into_values() {
            let source = publication.source();
            let want = wanted(source, &id, view);
            if publication.is_desired() != want {
                publication.set_subscribed(want);
            }
            match source {
                TrackSource::Screenshare if !want => {
                    let tile = format!("{id}{}", screen::TILE_SUFFIX);
                    let name = format!("tela de {}", display_name(&participant));
                    video::offer_tile(ui, &tile, &name);
                }
                TrackSource::Camera if want => set_camera_quality(&publication, &id, view),
                _ => {}
            }
        }
    }
}

fn set_camera_quality(publication: &RemoteTrackPublication, person: &str, view: &View) {
    if publication.simulcasted() {
        publication.set_video_quality(camera_quality(person, view));
    }
}

/// A tela e o som dela saem calados (mudos) até alguém clicar em assistir:
/// o dynacast só desliga uma camada depois que alguém já viu e largou, e
/// antes disso quem mostra mandaria a tela inteira para ninguém.
fn hold_until_watched(track: &LocalTrack) {
    track.mute();
}

/// Alguém assinou uma faixa nossa: se é a tela, começa a mandar. Quando
/// todo mundo larga, o dynacast para a tela de novo.
fn someone_watching(track: &LocalTrack) {
    if matches!(
        track.source(),
        TrackSource::Screenshare | TrackSource::ScreenshareAudio
    ) {
        track.unmute();
    }
}

/// O nome para mostrar; sem nome, o id.
fn display_name(participant: &RemoteParticipant) -> String {
    match participant.name() {
        name if name.is_empty() => participant.identity().to_string(),
        name => name,
    }
}

/// O que a rede pede para a chamada em andamento.
enum Control {
    Mute(bool),
    Camera(bool),
    /// Compartilhar uma tela ou janela, ou parar (`None`).
    Share(Option<ShareRequest>),
    /// A pessoa trocou o microfone, a saída ou a câmera nas configurações.
    Devices,
    /// O grupo trocou de época: chave nova da mídia.
    Key(MediaKey),
    /// Marcar um ponto na tela que alguém mostra (`pointer.rs`).
    Point {
        person: String,
        x: f32,
        y: f32,
    },
    Leave,
}

/// O que compartilhar.
#[derive(Debug, Clone)]
pub struct ShareRequest {
    /// O id de um `screen::ShareSource`.
    pub source_id: String,
    /// Como a lista chama ("tela 1", o título da janela), para o tile.
    pub name: String,
    /// Levar o som junto.
    pub audio: bool,
    /// Deixar quem assiste marcar pontos na tela (`pointer.rs`).
    pub pointer: bool,
}

/// Controle de uma chamada. Largar o `CallHandle` também desliga ela.
pub struct CallHandle {
    pub conversation_id: ConversationId,
    control: UnboundedSender<Control>,
}

impl CallHandle {
    pub fn set_muted(&self, muted: bool) {
        let _ = self.control.send(Control::Mute(muted));
    }

    pub fn set_camera(&self, on: bool) {
        let _ = self.control.send(Control::Camera(on));
    }

    pub fn set_share(&self, request: Option<ShareRequest>) {
        let _ = self.control.send(Control::Share(request));
    }

    pub fn devices_changed(&self) {
        let _ = self.control.send(Control::Devices);
    }

    /// O grupo MLS da conversa mudou de época: cifra com a chave nova.
    pub fn set_key(&self, key: MediaKey) {
        let _ = self.control.send(Control::Key(key));
    }

    /// Marca um ponto (x e y de 0 a 1) na tela que `person` está mostrando.
    pub fn point_at(&self, person: String, x: f32, y: f32) {
        let _ = self.control.send(Control::Point { person, x, y });
    }

    pub fn leave(&self) {
        let _ = self.control.send(Control::Leave);
    }
}

/// Entra na sala do LiveKit com o token que o servidor mandou. `key` é a
/// chave de mídia da época atual do grupo.
pub fn start(
    conversation_id: ConversationId,
    url: String,
    token: String,
    key: MediaKey,
    net: UnboundedSender<Command>,
    ui: slint::Weak<AppWindow>,
    devices: Devices,
) -> CallHandle {
    let (control, control_rx) = unbounded_channel();
    viewing().reset();
    tokio::spawn(async move {
        let mut video = Video::new(devices);
        let entry = Entry { url, token, key };
        let reason = run(
            conversation_id,
            &entry,
            control_rx,
            &net,
            &ui,
            &mut video,
            volume::shared(),
        )
        .await
        .err();
        video.stop_all();
        video::clear_tiles(&ui);
        pointer::close_overlay(&ui);
        let _ = net.send(Command::CallEnded {
            conversation_id,
            reason,
        });
    });
    CallHandle {
        conversation_id,
        control,
    }
}

/// O que é preciso para entrar na sala: endereço e token do LiveKit e a
/// chave de mídia da época atual.
struct Entry {
    url: String,
    token: String,
    key: MediaKey,
}

/// A chamada do começo ao fim. `Ok` quando a pessoa saiu; `Err` com uma
/// frase para a tela quando não deu para entrar ou a chamada caiu.
async fn run(
    conversation_id: ConversationId,
    entry: &Entry,
    mut control: UnboundedReceiver<Control>,
    net: &UnboundedSender<Command>,
    ui: &slint::Weak<AppWindow>,
    video: &mut Video,
    volumes: &Volumes,
) -> Result<(), String> {
    let devices = &video.devices.clone();
    // Precisa viver a chamada inteira: largar desliga microfone e som.
    let audio = PlatformAudio::new().map_err(|err| format!("o som da chamada não abriu: {err}"))?;
    log_audio_devices(&audio);
    let mut applied = Applied::default();
    if let Err(reason) = use_audio_devices(&audio, devices, false, true, &mut applied) {
        let _ = net.send(Command::CallWarning(reason));
    }
    let mut options = RoomOptions::default();
    options.encryption = Some(sframe::options(&entry.key));
    // Cada faixa é assinada à mão (`sync_subscriptions`), e quem publica só
    // manda as camadas que alguém está vendo.
    options.auto_subscribe = false;
    options.dynacast = true;
    let (room, mut events) = Room::connect(&entry.url, &entry.token, options)
        .await
        .map_err(|err| format!("não deu para entrar na chamada: {err}"))?;

    // O WebRTC só liga o microfone ao transporte depois da primeira conexão;
    // o desvio da redução de ruído entra agora, antes de o microfone gravar.
    crate::noise::install();
    let mic = LocalAudioTrack::create_audio_track("microfone", audio.rtc_source());
    room.local_participant()
        .publish_track(LocalTrack::Audio(mic.clone()), mic_options())
        .await
        .map_err(|err| format!("o microfone não entrou na chamada: {err}"))?;
    sframe::use_latest_key(&room);
    let _ = net.send(Command::CallJoined(conversation_id));
    crate::sound::play_call_if_on(ui, crate::sound::Cue::Joined);

    let me = room.local_participant();
    let me_id = me.identity().to_string();
    let mut names: HashMap<String, String> = room
        .remote_participants()
        .into_values()
        .map(|p| (p.identity().to_string(), p.name()))
        .collect();
    names.insert(me_id.clone(), me.name());
    let mut speaking = Speaking::default();
    // O que o LiveKit diz (reserva para quem não tem medição aqui).
    let mut livekit_speaking: HashSet<String> = HashSet::new();
    let mut meters = Meters::default();
    levels::set_muted(false);
    let mut muted = false;
    let mut status = Status::default();
    let mut audio_stats = AudioStats::default();
    let mut lost_samples = 0u32;
    let mut own_sent: Option<u64> = None;
    let mut own_silent = 0u32;
    let mut stats_tick = interval(STATS);
    stats_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut view = viewing().get();
    // Quem já estava na sala não dispara `TrackPublished`.
    sync_subscriptions(&room, &view, ui);
    // O que a tela já tem; só manda de novo quando muda.
    let mut shown = Vec::new();
    let mut tick = interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut device_check = interval(DEVICE_CHECK);
    device_check.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            order = control.recv() => match order {
                Some(Control::Mute(true)) => {
                    mic.mute();
                    muted = true;
                    levels::set_muted(true);
                    speaking.forget(&me_id);
                }
                Some(Control::Mute(false)) => {
                    mic.unmute();
                    muted = false;
                    levels::set_muted(false);
                }
                Some(Control::Camera(true)) => {
                    if let Err(reason) = video.publish_camera(&room, net, ui).await {
                        let _ = net.send(Command::CameraFailed(reason));
                    }
                }
                Some(Control::Camera(false)) => video.unpublish_camera(&room, ui).await,
                Some(Control::Share(Some(request))) => {
                    if let Err(reason) = video.publish_screen(&room, request, net, ui).await {
                        let _ = net.send(Command::ShareFailed(reason));
                    }
                }
                Some(Control::Devices) => {
                    if let Err(reason) = use_audio_devices(&audio, devices, true, true, &mut applied) {
                        let _ = net.send(Command::CallWarning(reason));
                    }
                    // Câmera ligada e outra escolhida: desliga e liga com a nova.
                    let wanted = devices.get().camera.map(|c| c.name);
                    if video.camera.is_some() && video.camera_name != wanted {
                        video.unpublish_camera(&room, ui).await;
                        if let Err(reason) = video.publish_camera(&room, net, ui).await {
                            let _ = net.send(Command::CameraFailed(reason));
                        }
                    }
                }
                Some(Control::Share(None)) => video.unpublish_screen(&room, ui).await,
                Some(Control::Key(key)) => sframe::set_key(&room, &key),
                // Vai para todos da sala (cifrado como a mídia): quem mostra
                // põe na tela de verdade, quem assiste junto vê no tile.
                Some(Control::Point { person, x, y }) => {
                    let packet = DataPacket {
                        payload: pointer::encode(&person, x, y),
                        topic: Some(pointer::TOPIC.into()),
                        reliable: true,
                        ..Default::default()
                    };
                    if let Err(err) = me.publish_data(packet).await {
                        eprintln!("ponteiro: não saiu: {err}");
                    }
                }
                // `None`: a rede largou o controle, então sai também.
                Some(Control::Leave) | None => {
                    crate::sound::play_call_if_on(ui, crate::sound::Cue::Left);
                    let _ = room.close().await;
                    return Ok(());
                }
            },
            event = events.recv() => match event {
                Some(RoomEvent::Disconnected { reason }) => {
                    return Err(format!("a chamada caiu ({reason:?})"));
                }
                None => return Err("a chamada caiu".into()),
                Some(RoomEvent::ParticipantConnected(p)) => {
                    crate::sound::play_call_if_on(ui, crate::sound::Cue::Joined);
                    names.insert(p.identity().to_string(), p.name());
                }
                Some(RoomEvent::ParticipantDisconnected(p)) => {
                    crate::sound::play_call_if_on(ui, crate::sound::Cue::Left);
                    let id = p.identity().to_string();
                    names.remove(&id);
                    speaking.forget(&id);
                    levels::forget(Some(&id));
                    // Se voltar mostrando a tela, é outro convite.
                    viewing().watch_screen(&id, false);
                }
                Some(RoomEvent::TrackPublished { .. }) => sync_subscriptions(&room, &view, ui),
                // O pedido de uma faixa falhou: antes ficava assim, sem som
                // daquela pessoa até sair e entrar. Pede de novo.
                Some(RoomEvent::TrackSubscriptionFailed { participant, error, track_sid }) => {
                    crate::diag::report(format!(
                        "chamada: não deu para receber uma faixa de {}: {error}; pedindo de novo",
                        participant.name()
                    ));
                    if let Some(publication) = participant.track_publications().get(&track_sid) {
                        publication.set_subscribed(false);
                    }
                    sync_subscriptions(&room, &view, ui);
                }
                Some(RoomEvent::LocalTrackSubscribed { track }) => someone_watching(&track),
                // Parou de mostrar (ou trocou de janela: vem outra faixa logo
                // depois, e quem assistia continua assistindo).
                Some(RoomEvent::TrackUnpublished { publication, participant })
                    if publication.source() == TrackSource::Screenshare =>
                {
                    video.unwatch(&publication.sid(), ui);
                    let tile = format!("{}{}", participant.identity(), screen::TILE_SUFFIX);
                    video::remove_tile(ui, &tile);
                }
                // O evento traz só quem mudou desde o último aviso; quem
                // continua falando não vem nele. O estado de cada pessoa fica
                // guardado no próprio participante (`is_speaking`).
                Some(RoomEvent::ActiveSpeakersChanged { .. }) => {
                    livekit_speaking = room
                        .remote_participants()
                        .into_values()
                        .filter(|p| p.is_speaking())
                        .map(|p| p.identity().to_string())
                        .collect();
                    if me.is_speaking() {
                        livekit_speaking.insert(me_id.clone());
                    }
                }
                // O áudio de quem entra é tocado sozinho pelo WebRTC; só
                // falta pôr o volume que a pessoa escolheu para ele, e medir
                // a voz para o destaque.
                Some(RoomEvent::TrackSubscribed { track: RemoteTrack::Audio(track), publication, participant }) => {
                    let id = participant.identity().to_string();
                    if let Some(kind) = volume_kind(publication.source()) {
                        let level = volumes.get(&id, kind);
                        volume::apply(&track.rtc_track(), kind, level);
                    }
                    if publication.source() == TrackSource::Microphone {
                        meters.start(publication.sid().to_string(), id, &track);
                    }
                }
                Some(RoomEvent::TrackSubscribed { track: RemoteTrack::Video(track), publication, participant })
                    if publication.source() == TrackSource::Camera =>
                {
                    set_camera_quality(&publication, &participant.identity().to_string(), &view);
                    video.watch(track, &participant, "", "", false, ui);
                }
                Some(RoomEvent::TrackSubscribed { track: RemoteTrack::Video(track), publication, participant })
                    if publication.source() == TrackSource::Screenshare =>
                {
                    video.watch(track, &participant, screen::TILE_SUFFIX, "tela de ", true, ui);
                    let tile = format!("{}{}", participant.identity(), screen::TILE_SUFFIX);
                    video::set_pointer(ui, &tile, publication.name() == pointer::TRACK_NAME);
                }
                // Um quadro que não abriu: chave errada ou faltando. Só vai
                // para o log; a pessoa nota pelo silêncio.
                Some(RoomEvent::E2eeStateChanged { participant, state })
                    if !matches!(state, EncryptionState::New | EncryptionState::Ok) =>
                {
                    crate::diag::report(format!(
                        "chamada: falha na cifra com {}: {state:?}",
                        participant.name()
                    ));
                }
                Some(RoomEvent::TrackUnsubscribed { publication, participant, .. }) => {
                    meters.stop(&publication.sid().to_string());
                    video.unwatch(&publication.sid(), ui);
                    // Parou de assistir, mas a pessoa continua mostrando:
                    // o tile volta a ser o convite.
                    if participant.track_publications().contains_key(&publication.sid()) {
                        sync_subscriptions(&room, &view, ui);
                    }
                }
                // Um amigo marcou um ponto numa tela da chamada.
                Some(RoomEvent::DataReceived { payload, topic: Some(topic), participant: Some(from), .. })
                    if topic == pointer::TOPIC =>
                {
                    if let Some((to, x, y)) = pointer::decode(&payload) {
                        let name = display_name(&from);
                        if to == me_id {
                            // Só vale enquanto mostramos com o ponteiro ligado.
                            if video.pointer_on {
                                pointer::show(ui, screen::ME.into(), x, y, name, true);
                            }
                        } else {
                            pointer::show(ui, format!("{to}{}", screen::TILE_SUFFIX), x, y, name, false);
                        }
                    }
                }
                // Quem entra e sai é ouvido sozinho; o resto não interessa aqui.
                Some(_) => {}
            },
            () = volumes.changed() => apply_volumes(&room, volumes),
            () = viewing().changed.notified() => {
                view = viewing().get();
                sync_subscriptions(&room, &view, ui);
            }
            // Também confere aqui quem saiu ou mudou acima: o envio fica num
            // lugar só, no máximo dez vezes por segundo.
            _ = tick.tick() => {}
            // No "padrão do sistema", segue o sistema: fone ligado ou tirado
            // no meio da chamada troca a saída e o microfone na hora.
            // Ping, perda e taxa do áudio de cada um (vão para o log).
            _ = stats_tick.tick() => {
                let mut sent = None;
                let route = match room.get_stats().await {
                    Ok(stats) => {
                        status.ping_ms = ping_ms(&stats);
                        sent = own_audio_packets(&stats);
                        Some(route_summary(&stats))
                    }
                    Err(_) => None,
                };
                audio_stats.sample(&room, &names, status.ping_ms, route).await;
                // Nossa subida: o microfone ligado e nenhum pacote saindo.
                if !muted && sent.is_some() && sent == own_sent {
                    own_silent += 1;
                } else {
                    own_silent = 0;
                }
                own_sent = sent;
                if matches!(me.connection_quality(), ConnectionQuality::Lost) {
                    lost_samples += 1;
                } else {
                    lost_samples = 0;
                }
                // Não chega nada de alguém com o microfone ligado: pede só a
                // faixa dessa pessoa de novo, sem derrubar a chamada (o
                // problema pode ser dela, e os outros continuam se ouvindo).
                let mut gave_up = false;
                for id in audio_stats.stalled() {
                    let tries = audio_stats.retries.entry(id.clone()).or_default();
                    if *tries >= RESUBSCRIBES {
                        gave_up = true;
                        continue;
                    }
                    *tries += 1;
                    crate::diag::report(format!(
                        "chamada: sem áudio de {}; pedindo a faixa de novo ({}ª vez)",
                        names.get(&id).map_or(id.as_str(), String::as_str),
                        tries
                    ));
                    audio_stats.forget(&id);
                    resubscribe_mic(&room, &id);
                    sync_subscriptions(&room, &view, ui);
                }
                // Entrar de novo só quando o problema é nosso: a conexão
                // caiu, nosso áudio não sai, ou não chega de ninguém mesmo
                // depois de pedir as faixas de novo.
                let nobody = gave_up && audio_stats.hearing_nobody(&room);
                if lost_samples >= STALLED_SAMPLES || own_silent >= STALLED_SAMPLES || nobody {
                    crate::diag::report(format!(
                        "chamada: travada (conexão {:?}, áudio saindo: {}, ouvindo alguém: {}); entrando de novo",
                        me.connection_quality(),
                        own_silent < STALLED_SAMPLES,
                        !nobody,
                    ));
                    let _ = room.close().await;
                    return Err(REJOIN.into());
                }
            }
            _ = device_check.tick() => {
                if let Err(reason) = use_audio_devices(&audio, devices, true, false, &mut applied) {
                    eprintln!("som: {reason}");
                }
            }
        }
        let now = Instant::now();
        speaking.update(active_speakers(&me_id, &names, &livekit_speaking), now);
        let screen_audio = sharing_audio(&room);
        status.muted = muted_people(&room);
        if muted {
            status.muted.insert(me_id.clone());
        }
        status.quality = room
            .remote_participants()
            .into_iter()
            .map(|(id, p)| (id.to_string(), quality_code(p.connection_quality())))
            .collect();
        status
            .quality
            .insert(me_id.clone(), quality_code(me.connection_quality()));
        let now_people = people(&me_id, &names, &speaking, &screen_audio, &status, now);
        if now_people != shown {
            shown = now_people;
            let _ = net.send(Command::CallPeople {
                conversation_id,
                people: shown.clone(),
            });
        }
    }
}

/// De quanto em quanto tempo mede o ping e a qualidade do áudio recebido.
const STATS: Duration = Duration::from_secs(3);
/// E de quanto em quanto tempo escreve isso no log.
const STATS_LOG: Duration = Duration::from_secs(15);

/// Quem está com o microfone desligado (ou sem microfone na chamada).
fn muted_people(room: &Room) -> HashSet<String> {
    room.remote_participants()
        .into_iter()
        .filter(|(_, p)| {
            !p.track_publications().values().any(|publication| {
                publication.source() == TrackSource::Microphone && !publication.is_muted()
            })
        })
        .map(|(identity, _)| identity.to_string())
        .collect()
}

/// Ping até o servidor de chamadas: o tempo de ida e volta do par ICE em uso.
fn ping_ms(stats: &livekit::rtc_engine::SessionStats) -> u32 {
    use livekit::webrtc::stats::RtcStats;
    stats
        .subscriber_stats
        .iter()
        .chain(&stats.publisher_stats)
        .filter_map(|s| match s {
            RtcStats::CandidatePair(pair) if pair.candidate_pair.nominated => {
                Some(pair.candidate_pair.current_round_trip_time)
            }
            _ => None,
        })
        .find(|rtt| *rtt > 0.0)
        .map_or(0, |rtt| (rtt * 1000.0).round() as u32)
}

/// Por onde a chamada está passando e como o envio está, para o log:
/// "subida udp/srflx 2400 kbps livres" quer dizer UDP direto; "tcp" ou
/// "relay" mostram que caiu no plano B (TCP ou TURN), onde uma perda trava
/// voz e vídeo juntos. Para cada vídeo que sai: tamanho, quadros, taxa alvo
/// e o que está limitando (cpu ou banda).
fn route_summary(stats: &livekit::rtc_engine::SessionStats) -> String {
    use livekit::webrtc::stats::RtcStats;
    let pair = |list: &[RtcStats], name: &str| -> String {
        let Some(pair) = list.iter().find_map(|s| match s {
            RtcStats::CandidatePair(p) if p.candidate_pair.nominated => Some(&p.candidate_pair),
            _ => None,
        }) else {
            return format!("{name} sem par ICE");
        };
        let local = list.iter().find_map(|s| match s {
            RtcStats::LocalCandidate(c) if c.rtc.id == pair.local_candidate_id => {
                Some(&c.local_candidate)
            }
            _ => None,
        });
        let kind = local.map_or_else(
            || "?".to_string(),
            |c| {
                let mut text = format!(
                    "{}/{}",
                    c.protocol,
                    c.candidate_type
                        .map_or("?".to_string(), |t| format!("{t:?}").to_lowercase())
                );
                if let Some(relay) = c.relay_protocol {
                    text.push_str(&format!(" via {relay:?}").to_lowercase());
                }
                text
            },
        );
        let free = if pair.available_outgoing_bitrate > 0.0 {
            format!(
                " {:.0} kbps livres",
                pair.available_outgoing_bitrate / 1000.0
            )
        } else {
            String::new()
        };
        format!(
            "{name} {kind} rtt {:.0} ms{free}",
            pair.current_round_trip_time * 1000.0
        )
    };
    let mut parts = vec![
        pair(&stats.publisher_stats, "subida"),
        pair(&stats.subscriber_stats, "descida"),
    ];
    for s in &stats.publisher_stats {
        if let RtcStats::OutboundRtp(o) = s
            && o.stream.kind == "video"
            && o.outbound.frame_width > 0
        {
            parts.push(format!(
                "vídeo {}{}x{} {:.0} qps alvo {:.0} kbps limite {:?}",
                if o.outbound.rid.is_empty() {
                    String::new()
                } else {
                    format!("[{}] ", o.outbound.rid)
                },
                o.outbound.frame_width,
                o.outbound.frame_height,
                o.outbound.frames_per_second,
                o.outbound.target_bitrate / 1000.0,
                o.outbound.quality_limitation_reason,
            ));
        }
    }
    parts.join("; ")
}

/// Mede o áudio que chega de cada pessoa e, de tempos em tempos, escreve no
/// log: taxa do Opus, perda de pacotes e jitter. Voz "de ligação de 3G" com
/// taxa baixa e perda alta é rede; com taxa boa, é o microfone de quem fala
/// (fone Bluetooth em modo Hands-Free grava em qualidade de telefone).
#[derive(Default)]
struct AudioStats {
    /// Por pessoa: (bytes, pacotes recebidos, pacotes perdidos) da última medida.
    last: HashMap<String, (u64, u64, i64)>,
    logged: Option<Instant>,
    /// Por pessoa com o microfone ligado: quantas medidas seguidas sem
    /// chegar nenhum pacote de áudio dela.
    silent: HashMap<String, u32>,
    /// Por pessoa: quantas vezes já pedimos a faixa dela de novo sem voltar
    /// a chegar áudio.
    retries: HashMap<String, u32>,
}

impl AudioStats {
    async fn sample(
        &mut self,
        room: &Room,
        names: &HashMap<String, String>,
        ping: u32,
        route: Option<String>,
    ) {
        use livekit::webrtc::stats::RtcStats;
        let log_now = self.logged.is_none_or(|t| t.elapsed() >= STATS_LOG);
        let mut lines = Vec::new();
        for (identity, participant) in room.remote_participants() {
            let id = identity.to_string();
            let mics: Vec<_> = participant
                .track_publications()
                .into_values()
                .filter(|p| p.source() == TrackSource::Microphone)
                .collect();
            let Some(track) = mics.iter().find_map(|p| match p.track() {
                Some(RemoteTrack::Audio(track)) => Some(track),
                _ => None,
            }) else {
                // Pedimos a faixa e ela nunca chegou: também é não ouvir.
                if mics.iter().any(|p| p.is_desired() && !p.is_muted()) {
                    *self.silent.entry(id).or_default() += 1;
                } else {
                    self.silent.remove(&id);
                }
                continue;
            };
            let Ok(stats) = track.get_stats().await else {
                continue;
            };
            let Some(inbound) = stats.iter().find_map(|s| match s {
                RtcStats::InboundRtp(r) if r.stream.kind == "audio" => Some(r.clone()),
                _ => None,
            }) else {
                continue;
            };
            let now = (
                inbound.inbound.bytes_received,
                inbound.received.packets_received,
                inbound.received.packets_lost,
            );
            let previous = self.last.insert(id.clone(), now);
            let (bytes0, got0, lost0) = previous.unwrap_or(now);
            let mic_on = participant
                .track_publications()
                .values()
                .any(|publication| {
                    publication.source() == TrackSource::Microphone && !publication.is_muted()
                });
            if previous.is_some() && mic_on && now.1 == got0 {
                *self.silent.entry(id.clone()).or_default() += 1;
            } else {
                self.silent.remove(&id);
                if now.1 != got0 {
                    self.retries.remove(&id);
                }
            }
            if log_now {
                let kbps =
                    (now.0.saturating_sub(bytes0)) as f64 * 8.0 / 1000.0 / STATS.as_secs_f64();
                let got = now.1.saturating_sub(got0) as f64;
                let lost = (now.2 - lost0).max(0) as f64;
                let loss = if got + lost > 0.0 {
                    lost / (got + lost) * 100.0
                } else {
                    0.0
                };
                let name = names.get(&id).map_or(id.as_str(), String::as_str);
                lines.push(format!(
                    "{name}: {kbps:.0} kbps, perda {loss:.1}%, jitter {:.0} ms, conexão {:?}",
                    inbound.received.jitter * 1000.0,
                    participant.connection_quality(),
                ));
            }
        }
        if log_now {
            self.logged = Some(Instant::now());
            crate::diag::report(format!(
                "som: ping {ping} ms; {}",
                if lines.is_empty() {
                    "ninguém mandando áudio".into()
                } else {
                    lines.join("; ")
                }
            ));
            if let Some(route) = route {
                crate::diag::report(format!("rede: {route}"));
            }
        }
    }
}

impl AudioStats {
    /// De quem não chega áudio nenhum há [`STALLED_SAMPLES`] medidas, com o
    /// microfone ligado: a pessoa não está sendo ouvida.
    fn stalled(&self) -> Vec<String> {
        self.silent
            .iter()
            .filter(|(_, n)| **n >= STALLED_SAMPLES)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Recomeça a conta de alguém (a faixa foi pedida de novo).
    fn forget(&mut self, id: &str) {
        self.silent.remove(id);
        self.last.remove(id);
    }

    /// Ninguém com o microfone ligado está chegando: o problema é nosso.
    fn hearing_nobody(&self, room: &Room) -> bool {
        let talking: Vec<String> = room
            .remote_participants()
            .into_iter()
            .filter(|(_, p)| {
                p.track_publications().values().any(|publication| {
                    publication.source() == TrackSource::Microphone && !publication.is_muted()
                })
            })
            .map(|(identity, _)| identity.to_string())
            .collect();
        !talking.is_empty()
            && talking.iter().all(|id| {
                self.silent.contains_key(id)
                    || self.retries.get(id).is_some_and(|n| *n >= RESUBSCRIBES)
            })
    }
}

/// Cancela o pedido do microfone de alguém; `sync_subscriptions` pede de novo.
fn resubscribe_mic(room: &Room, id: &str) {
    for (identity, participant) in room.remote_participants() {
        if identity.to_string() != id {
            continue;
        }
        for publication in participant.track_publications().into_values() {
            if publication.source() == TrackSource::Microphone {
                publication.set_subscribed(false);
            }
        }
    }
}

/// Quantos pacotes de áudio nosso já saíram (None sem microfone publicado).
fn own_audio_packets(stats: &livekit::rtc_engine::SessionStats) -> Option<u64> {
    use livekit::webrtc::stats::RtcStats;
    stats.publisher_stats.iter().find_map(|s| match s {
        RtcStats::OutboundRtp(o) if o.stream.kind == "audio" => Some(o.sent.packets_sent),
        _ => None,
    })
}

/// Quantas vezes pedir a faixa de alguém de novo antes de desistir dela.
const RESUBSCRIBES: u32 = 2;

/// Quantas medidas ([`STATS`]) seguidas sem áudio de alguém, ou com a nossa
/// conexão caída, antes de entrar de novo na sala sozinho.
const STALLED_SAMPLES: u32 = 4;

/// O que `run` devolve quando a chamada travou e o app deve entrar de novo
/// sozinho (o que a pessoa fazia à mão: sair e entrar).
pub const REJOIN: &str = "chamada travada: entrando de novo";

/// Que volume vale para uma faixa de áudio: voz ou som da tela.
fn volume_kind(source: TrackSource) -> Option<volume::Kind> {
    match source {
        TrackSource::Microphone => Some(volume::Kind::Voice),
        TrackSource::ScreenshareAudio => Some(volume::Kind::Screen),
        _ => None,
    }
}

/// Põe de novo o volume escolhido em toda faixa de áudio que está tocando.
fn apply_volumes(room: &Room, volumes: &Volumes) {
    for (identity, participant) in room.remote_participants() {
        let id = identity.to_string();
        for publication in participant.track_publications().into_values() {
            let (Some(kind), Some(RemoteTrack::Audio(track))) =
                (volume_kind(publication.source()), publication.track())
            else {
                continue;
            };
            volume::apply(&track.rtc_track(), kind, volumes.get(&id, kind));
        }
    }
}

/// Como a voz sai (a mesma no teste de qualidade).
/// Voz em Opus até 64 kbps (o padrão do SDK é 48), com DTX e redundância
/// (RED) para cobrir pacote perdido. O WebRTC baixa sozinho se a rede apertar.
fn mic_options() -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::Microphone,
        audio_encoding: Some(livekit::options::AudioPreset::new(64_000).encoding),
        ..Default::default()
    }
}

/// Quem está mandando o som da tela agora.
fn sharing_audio(room: &Room) -> HashSet<String> {
    room.remote_participants()
        .into_iter()
        .filter(|(_, p)| {
            p.track_publications()
                .values()
                .any(|publication| publication.source() == TrackSource::ScreenshareAudio)
        })
        .map(|(identity, _)| identity.to_string())
        .collect()
}

/// Põe o microfone e a saída escolhidos no som da chamada. Com `switch`, a
/// chamada já está tocando e o WebRTC precisa parar e religar o
/// dispositivo. Escolha desconectada vale como o padrão do sistema; o erro
/// é só quando o WebRTC recusa a troca.
/// De quanto em quanto tempo a chamada confere se o dispositivo padrão do
/// sistema mudou (fone ligado ou tirado).
const DEVICE_CHECK: Duration = Duration::from_secs(2);

/// O microfone e a saída que a chamada está usando agora (ids do WebRTC).
#[derive(Default)]
struct Applied {
    mic: Option<String>,
    speaker: Option<String>,
}

/// Põe na chamada o microfone e a saída escolhidos (ou os padrões do
/// sistema). Só troca o que mudou; `force` troca mesmo assim (a pessoa
/// acabou de escolher nas configurações). `switch`: o áudio já está tocando.
fn use_audio_devices(
    audio: &PlatformAudio,
    devices: &Devices,
    switch: bool,
    force: bool,
    applied: &mut Applied,
) -> Result<(), String> {
    let prefs = devices.get();
    let before_mic = applied.mic.clone();
    let before_speaker = applied.speaker.clone();
    let before = (before_mic.as_deref(), before_speaker.as_deref());
    let as_choice = |id: &RecordingOrPlayout| devices::Choice {
        id: id.0.clone(),
        name: id.1.clone(),
    };
    let mics: Vec<RecordingOrPlayout> = audio
        .recording_devices()
        .map(|d| (d.id.as_str().to_owned(), d.name))
        .collect();
    let speakers: Vec<RecordingOrPlayout> = audio
        .playout_devices()
        .map(|d| (d.id.as_str().to_owned(), d.name))
        .collect();
    let mic_list: Vec<_> = mics.iter().map(as_choice).collect();
    let speaker_list: Vec<_> = speakers.iter().map(as_choice).collect();

    let mic = pick(
        &mic_list,
        &prefs.mic,
        crate::system_audio::communication_default(false),
        devices::default_mic_name(),
    );
    if let Some(mic) = mic
        && (force || applied.mic.as_deref() != Some(mic.id.as_str()))
    {
        let id = RecordingDeviceId::from_unchecked_guid(&mic.id);
        let done = if switch {
            audio.switch_recording_device(&id)
        } else {
            audio.set_recording_device(&id)
        };
        done.map_err(|err| format!("não deu para trocar o microfone: {err}"))?;
        eprintln!("som: microfone {} ({})", mic.name, mic.id);
        applied.mic = Some(mic.id);
    }
    let speaker = pick(
        &speaker_list,
        &prefs.speaker,
        crate::system_audio::communication_default(true),
        devices::default_speaker_name(),
    );
    if let Some(speaker) = speaker
        && (force || applied.speaker.as_deref() != Some(speaker.id.as_str()))
    {
        let id = PlayoutDeviceId::from_unchecked_guid(&speaker.id);
        let done = if switch {
            audio.switch_playout_device(&id)
        } else {
            audio.set_playout_device(&id)
        };
        done.map_err(|err| format!("não deu para trocar a saída de áudio: {err}"))?;
        eprintln!("som: saída {} ({})", speaker.name, speaker.id);
        applied.speaker = Some(speaker.id);
    }
    // Microfone ou saída novos abrem sessão de áudio nova no Windows: diz
    // de novo nela se é para abaixar os outros sons (`system_audio`).
    if force || before != (applied.mic.as_deref(), applied.speaker.as_deref()) {
        crate::system_audio::apply_ducking();
    }
    Ok(())
}

/// Lista no log os dispositivos que o WebRTC enxerga e os padrões do sistema,
/// para dar para descobrir por que um fone não toca (`%APPDATA%\mothh\*.log`).
fn log_audio_devices(audio: &PlatformAudio) {
    for d in audio.recording_devices() {
        eprintln!("som: microfone disponível: {} ({})", d.name, d.id.as_str());
    }
    for d in audio.playout_devices() {
        eprintln!("som: saída disponível: {} ({})", d.name, d.id.as_str());
    }
    eprintln!(
        "som: padrão do sistema: microfone {:?}, saída {:?}; de comunicação: {:?}, {:?}",
        devices::default_mic_name(),
        devices::default_speaker_name(),
        crate::system_audio::communication_default(false),
        crate::system_audio::communication_default(true),
    );
}

/// Id e nome de um dispositivo do WebRTC.
type RecordingOrPlayout = (String, String);

/// O dispositivo da lista do WebRTC a usar: o escolhido ou, no padrão do
/// sistema, o de comunicação (`communication_id`, Windows; é o que funciona
/// com fone Bluetooth) e, sem ele, o padrão normal (`default_name`, achado
/// pelo nome). `None`: não mexe, o WebRTC fica com o que já tem.
fn pick(
    list: &[devices::Choice],
    chosen: &Option<devices::Choice>,
    communication_id: Option<String>,
    default_name: Option<String>,
) -> Option<devices::Choice> {
    match devices::position(list, chosen) {
        0 => communication_id
            .and_then(|id| list.iter().find(|c| c.id.eq_ignore_ascii_case(&id)))
            .or_else(|| {
                let name = default_name?;
                list.iter().find(|c| c.name == name)
            })
            .cloned(),
        i => list.get(i - 1).cloned(),
    }
}

/// Os vídeos de uma chamada: a nossa câmera e a nossa tela, se ligadas, e
/// os que assistimos.
struct Video {
    /// Qual câmera usar.
    devices: Devices,
    /// A faixa da câmera publicada e a captura que alimenta ela.
    camera: Option<(TrackSid, CameraCapture)>,
    /// O nome da câmera em uso (`None`: a do sistema), para saber se a
    /// escolha nas configurações mudou.
    camera_name: Option<String>,
    /// A faixa da tela publicada e a captura dela.
    screen: Option<(TrackSid, ScreenCapture)>,
    /// O som da tela, quando vai junto.
    screen_audio: Option<(TrackSid, SoundCapture)>,
    /// A tela vai com o "ponteiro dos amigos": as marcas de quem assiste
    /// valem e aparecem por cima da tela de verdade.
    pointer_on: bool,
    /// Vídeos dos outros: a tarefa que copia os quadros e o id do tile.
    watching: HashMap<TrackSid, (JoinHandle<()>, String)>,
}

impl Video {
    fn new(devices: Devices) -> Self {
        Self {
            devices,
            camera: None,
            camera_name: None,
            screen: None,
            screen_audio: None,
            pointer_on: false,
            watching: HashMap::new(),
        }
    }

    /// Liga a câmera e publica em 360p a 30 quadros. A captura avisa a rede se parar.
    async fn publish_camera(
        &mut self,
        room: &Room,
        net: &UnboundedSender<Command>,
        ui: &slint::Weak<AppWindow>,
    ) -> Result<(), String> {
        if self.camera.is_some() {
            return Ok(());
        }
        let source = NativeVideoSource::new(
            VideoResolution {
                width: video::WIDTH,
                height: video::HEIGHT,
            },
            false,
        );
        let track =
            LocalVideoTrack::create_video_track("camera", RtcVideoSource::Native(source.clone()));
        let publication = room
            .local_participant()
            .publish_track(
                LocalTrack::Video(track),
                TrackPublishOptions {
                    source: TrackSource::Camera,
                    video_encoding: Some(video::ENCODING),
                    // Uma camada de 180p junto, para o LiveKit mandar a menor
                    // a quem tem a rede fraca sem a VPS recodificar nada.
                    simulcast: true,
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| format!("a câmera não entrou na chamada: {err}"))?;
        sframe::use_latest_key(room);
        video::add_tile(ui, video::ME, "você", false);
        let chosen = self.devices.get().camera;
        let index = tokio::task::spawn_blocking({
            let chosen = chosen.clone();
            move || devices::camera_index(&chosen)
        })
        .await
        .unwrap_or(nokhwa::utils::CameraIndex::Index(0));
        let net = net.clone();
        let capture = video::start_camera(index, source, ui.clone(), move |reason| {
            let _ = net.send(Command::CameraFailed(reason));
        });
        self.camera = Some((publication.sid(), capture));
        self.camera_name = chosen.map(|c| c.name);
        Ok(())
    }

    async fn unpublish_camera(&mut self, room: &Room, ui: &slint::Weak<AppWindow>) {
        self.camera_name = None;
        if let Some((sid, capture)) = self.camera.take() {
            video::remove_tile(ui, video::ME);
            // A thread da câmera espera o próximo quadro para parar.
            let _ = tokio::task::spawn_blocking(move || drop(capture)).await;
            let _ = room.local_participant().unpublish_track(&sid).await;
        }
    }

    /// Compartilha a tela ou janela pedida em até 1080p a 30 quadros por
    /// segundo, e o som dela se for pedido. Trocar de tela para a anterior
    /// antes.
    async fn publish_screen(
        &mut self,
        room: &Room,
        request: ShareRequest,
        net: &UnboundedSender<Command>,
        ui: &slint::Weak<AppWindow>,
    ) -> Result<(), String> {
        self.unpublish_screen(room, ui).await;
        let source = NativeVideoSource::new(
            VideoResolution {
                width: screen::WIDTH,
                height: screen::HEIGHT,
            },
            true,
        );
        // O nome da faixa avisa quem assiste que dá para marcar pontos.
        let track_name = if request.pointer {
            pointer::TRACK_NAME
        } else {
            "tela"
        };
        let track = LocalTrack::Video(LocalVideoTrack::create_video_track(
            track_name,
            RtcVideoSource::Native(source.clone()),
        ));
        let publication = room
            .local_participant()
            .publish_track(
                track.clone(),
                TrackPublishOptions {
                    source: TrackSource::Screenshare,
                    // 1080p a 30 quadros, mais uma camada 720p para quem
                    // tem a rede fraca. Com a rede ou a CPU no limite, o
                    // padrão da tela (manter a resolução) derrubava os
                    // quadros; o equilíbrio cede um pouco de cada.
                    video_encoding: Some(screen::ENCODING),
                    simulcast: true,
                    simulcast_layers: Some(vec![screen::LOW_LAYER]),
                    degradation_preference: Some(DegradationPreference::Balanced),
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| format!("a tela não entrou na chamada: {err}"))?;
        hold_until_watched(&track);
        sframe::use_latest_key(room);
        let label = if request.source_id.starts_with("s:") {
            format!("você mostra: {}", request.name)
        } else {
            format!("você mostra a janela: {}", request.name)
        };
        video::add_tile(ui, screen::ME, &label, false);
        let failed = net.clone();
        let capture = screen::start_share(
            request.source_id.clone(),
            source,
            ui.clone(),
            move |reason| {
                let _ = failed.send(Command::ShareFailed(reason));
            },
        );
        self.screen = Some((publication.sid(), capture));
        if request.pointer {
            self.pointer_on = true;
            pointer::open_overlay(ui, request.source_id.clone());
        }
        if request.audio && share_audio::supported() {
            // Sem som a tela continua: só avisa.
            if let Err(reason) = self
                .publish_screen_audio(room, &request.source_id, net)
                .await
            {
                let _ = net.send(Command::CallWarning(reason));
            }
        }
        Ok(())
    }

    /// Publica o som da tela (`source_id` diz se é a tela toda ou uma
    /// janela) como música: estéreo, sem cancelamento de eco nem redução de
    /// ruído, sem cortar nos silêncios.
    async fn publish_screen_audio(
        &mut self,
        room: &Room,
        source_id: &str,
        net: &UnboundedSender<Command>,
    ) -> Result<(), String> {
        let target = match source_id.strip_prefix("w:").and_then(|id| id.parse().ok()) {
            Some(window) => share_audio::Target::Window(window),
            None => share_audio::Target::Screen,
        };
        let source = NativeAudioSource::new(
            AudioSourceOptions {
                echo_cancellation: false,
                noise_suppression: false,
                auto_gain_control: false,
            },
            share_audio::RATE,
            share_audio::CHANNELS,
            100,
        );
        let track = LocalTrack::Audio(LocalAudioTrack::create_audio_track(
            "som da tela",
            RtcAudioSource::Native(source.clone()),
        ));
        let publication = room
            .local_participant()
            .publish_track(
                track.clone(),
                TrackPublishOptions {
                    source: TrackSource::ScreenshareAudio,
                    audio_encoding: Some(livekit::options::audio::MUSIC_STEREO.encoding),
                    dtx: false,
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| format!("o som da tela não entrou na chamada: {err}"))?;
        hold_until_watched(&track);
        sframe::use_latest_key(room);
        let net = net.clone();
        let capture = share_audio::start(
            target,
            source,
            tokio::runtime::Handle::current(),
            move |reason| {
                let _ = net.send(Command::CallWarning(reason));
            },
        );
        self.screen_audio = Some((publication.sid(), capture));
        Ok(())
    }

    async fn unpublish_screen(&mut self, room: &Room, ui: &slint::Weak<AppWindow>) {
        if let Some((sid, capture)) = self.screen_audio.take() {
            let _ = tokio::task::spawn_blocking(move || drop(capture)).await;
            let _ = room.local_participant().unpublish_track(&sid).await;
        }
        if std::mem::take(&mut self.pointer_on) {
            pointer::close_overlay(ui);
        }
        if let Some((sid, capture)) = self.screen.take() {
            video::remove_tile(ui, screen::ME);
            let _ = tokio::task::spawn_blocking(move || drop(capture)).await;
            let _ = room.local_participant().unpublish_track(&sid).await;
        }
    }

    /// Começa a mostrar um vídeo de alguém num tile. O id do tile é o da
    /// pessoa mais `suffix` (vazio para a câmera), e o nome ganha `prefix`.
    fn watch(
        &mut self,
        track: RemoteVideoTrack,
        participant: &RemoteParticipant,
        suffix: &str,
        prefix: &str,
        enlarge: bool,
        ui: &slint::Weak<AppWindow>,
    ) {
        let id = participant.identity().to_string();
        let name = display_name(participant);
        let tile = format!("{id}{suffix}");
        let sid = track.sid();
        video::add_tile(ui, &tile, &format!("{prefix}{name}"), enlarge);
        let ui = ui.clone();
        let tile_id = tile.clone();
        let task = tokio::spawn(async move {
            let mut frames = NativeVideoStream::new(track.rtc_track());
            let tile = video::TileFeed::new(&ui, &tile_id);
            // Com `MOTHH_FPS=1`, escreve no terminal quantos quadros por
            // segundo chegam de cada vídeo, para medir sem cronômetro.
            let measure = std::env::var("MOTHH_FPS").is_ok_and(|v| v == "1");
            let (mut count, mut since) = (0u32, Instant::now());
            while let Some(frame) = frames.next().await {
                tile.show(video::frame_to_pixels(&frame));
                if measure {
                    count += 1;
                    if since.elapsed() >= Duration::from_secs(1) {
                        let (w, h) = (frame.buffer.width(), frame.buffer.height());
                        eprintln!("[fps] {tile_id}: {count} quadros/s em {w}x{h}");
                        (count, since) = (0, Instant::now());
                    }
                }
            }
        });
        if let Some((old, _)) = self.watching.insert(sid, (task, tile)) {
            old.abort();
        }
    }

    fn unwatch(&mut self, sid: &TrackSid, ui: &slint::Weak<AppWindow>) {
        if let Some((task, id)) = self.watching.remove(sid) {
            task.abort();
            video::remove_tile(ui, &id);
        }
    }

    /// Fim da chamada: para tudo. As capturas próprias param sozinhas ao
    /// largar.
    fn stop_all(&mut self) {
        for (task, _) in self.watching.values() {
            task.abort();
        }
        self.watching.clear();
        if let Some((_, capture)) = self.camera.take() {
            std::thread::spawn(move || drop(capture));
        }
        if let Some((_, capture)) = self.screen.take() {
            std::thread::spawn(move || drop(capture));
        }
        if let Some((_, capture)) = self.screen_audio.take() {
            std::thread::spawn(move || drop(capture));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn padrao_de_comunicacao_ganha_do_padrao_normal() {
        let c = |id: &str, name: &str| devices::Choice {
            id: id.into(),
            name: name.into(),
        };
        let list = [
            c("{0.0.0.00000000}.{a}", "Fones de ouvido (Fone BT)"),
            c("{0.0.0.00000000}.{b}", "Headset (Fone BT Hands-Free)"),
            c("{0.0.0.00000000}.{c}", "Alto-falantes (Realtek)"),
        ];
        let normal = Some("Fones de ouvido (Fone BT)".to_string());
        // Fone Bluetooth: o de comunicação é o Hands-Free, que funciona com o microfone aberto.
        let comm = Some("{0.0.0.00000000}.{B}".to_string());
        assert_eq!(
            pick(&list, &None, comm, normal.clone()).unwrap().name,
            "Headset (Fone BT Hands-Free)"
        );
        // Sem padrão de comunicação (Linux, macOS) ou ele sumiu: o padrão normal, pelo nome.
        assert_eq!(
            pick(&list, &None, None, normal.clone()).unwrap().name,
            "Fones de ouvido (Fone BT)"
        );
        assert_eq!(
            pick(&list, &None, Some("{sumiu}".into()), normal.clone())
                .unwrap()
                .name,
            "Fones de ouvido (Fone BT)"
        );
        // Escolhido nas configurações ganha dos dois.
        let chosen = Some(c("{0.0.0.00000000}.{c}", "Alto-falantes (Realtek)"));
        assert_eq!(
            pick(&list, &chosen, Some("{0.0.0.00000000}.{b}".into()), normal)
                .unwrap()
                .name,
            "Alto-falantes (Realtek)"
        );
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn pausa_curta_nao_apaga_o_destaque() {
        let t0 = Instant::now();
        let mut speaking = Speaking::default();
        speaking.update(set(&["ana"]), t0);
        assert!(speaking.is_speaking("ana", t0));
        // O LiveKit diz que ela parou (pausa entre palavras)...
        speaking.update(set(&[]), t0 + Duration::from_millis(400));
        assert!(speaking.is_speaking("ana", t0 + Duration::from_millis(600)));
        // ...e que voltou antes do HOLD vencer: o destaque nunca apagou.
        speaking.update(set(&["ana"]), t0 + Duration::from_millis(800));
        assert!(speaking.is_speaking("ana", t0 + Duration::from_secs(5)));
    }

    #[test]
    fn destaque_some_depois_do_hold() {
        let t0 = Instant::now();
        let mut speaking = Speaking::default();
        speaking.update(set(&["ana", "bia"]), t0);
        speaking.update(set(&["bia"]), t0 + Duration::from_secs(3));
        let later = t0 + Duration::from_secs(3) + HOLD;
        assert!(!speaking.is_speaking("ana", later));
        assert!(speaking.is_speaking("bia", later));
    }

    #[test]
    fn mutar_tira_o_destaque_na_hora() {
        let t0 = Instant::now();
        let mut speaking = Speaking::default();
        speaking.update(set(&["eu"]), t0);
        speaking.forget("eu");
        assert!(!speaking.is_speaking("eu", t0));
    }

    #[test]
    fn tela_so_baixa_de_quem_assistimos() {
        let mut view = View::default();
        assert!(wanted(TrackSource::Microphone, "ana", &view));
        assert!(wanted(TrackSource::Camera, "ana", &view));
        assert!(!wanted(TrackSource::Screenshare, "ana", &view));
        assert!(!wanted(TrackSource::ScreenshareAudio, "ana", &view));
        view.screens.insert("ana".into());
        assert!(wanted(TrackSource::Screenshare, "ana", &view));
        assert!(wanted(TrackSource::ScreenshareAudio, "ana", &view));
        assert!(!wanted(TrackSource::Screenshare, "bia", &view));
    }

    #[test]
    fn camera_grande_so_quando_ampliada() {
        let mut view = View::default();
        assert_eq!(camera_quality("ana", &view), VideoQuality::Low);
        view.focus.insert("ana".into());
        assert_eq!(camera_quality("ana", &view), VideoQuality::High);
        assert_eq!(camera_quality("bia", &view), VideoQuality::Low);
    }

    /// Com o LiveKit de verdade: quem mostra a tela não manda nada enquanto
    /// ninguém assiste, manda quando alguém clica em assistir e para de
    /// novo quando a pessoa larga. Mede os bytes que saem do app de quem
    /// mostra.
    ///
    /// `docker run --network host livekit/livekit-server --dev --bind 127.0.0.1`
    /// e `MOTHH_LIVEKIT_URL=ws://127.0.0.1:7880 MOTHH_LIVEKIT_KEY=devkey
    /// MOTHH_LIVEKIT_SECRET=secret`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "precisa de um LiveKit rodando"]
    async fn livekit_tela_so_sobe_com_alguem_assistindo() {
        use livekit::webrtc::prelude::{I420Buffer, VideoFrame, VideoRotation};
        use livekit::webrtc::stats::RtcStats;

        let var = |name| std::env::var(name).unwrap_or_else(|_| panic!("falta {name}"));
        let url = var("MOTHH_LIVEKIT_URL");
        let api_key = var("MOTHH_LIVEKIT_KEY");
        let api_secret = var("MOTHH_LIVEKIT_SECRET");
        let room_name = format!("tela-{}", uuid::Uuid::new_v4());
        let join = |who: &str| {
            let token = livekit_api::access_token::AccessToken::with_api_key(&api_key, &api_secret)
                .with_identity(who)
                .with_grants(livekit_api::access_token::VideoGrants {
                    room_join: true,
                    room: room_name.clone(),
                    ..Default::default()
                })
                .to_jwt()
                .unwrap();
            let url = url.clone();
            async move {
                // As mesmas opções da chamada de verdade (`run`).
                let mut options = RoomOptions::default();
                options.auto_subscribe = false;
                options.dynacast = true;
                Room::connect(&url, &token, options).await.unwrap()
            }
        };
        let (mostra, mut mostra_events) = join("mostra").await;
        let (assiste, mut events) = join("assiste").await;

        // A "tela": 1080p mudando a cada quadro, como `publish_screen`.
        let source = NativeVideoSource::new(
            VideoResolution {
                width: screen::WIDTH,
                height: screen::HEIGHT,
            },
            true,
        );
        let track =
            LocalVideoTrack::create_video_track("tela", RtcVideoSource::Native(source.clone()));
        mostra
            .local_participant()
            .publish_track(
                LocalTrack::Video(track.clone()),
                TrackPublishOptions {
                    source: TrackSource::Screenshare,
                    video_encoding: Some(screen::ENCODING),
                    simulcast: false,
                    degradation_preference: Some(DegradationPreference::Balanced),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        hold_until_watched(&LocalTrack::Video(track.clone()));
        let publisher = tokio::spawn(async move {
            while let Some(event) = mostra_events.recv().await {
                if let RoomEvent::LocalTrackSubscribed { track } = event {
                    someone_watching(&track);
                }
            }
        });
        let feed = tokio::spawn(async move {
            let mut n = 0u8;
            let mut tick = interval(Duration::from_millis(33));
            loop {
                tick.tick().await;
                let mut buffer = I420Buffer::new(screen::WIDTH, screen::HEIGHT);
                let (y, _, _) = buffer.data_mut();
                for (i, p) in y.iter_mut().enumerate() {
                    *p = (i as u8).wrapping_mul(7).wrapping_add(n);
                }
                n = n.wrapping_add(13);
                source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, buffer));
            }
        });

        let sent = || {
            let track = track.clone();
            async move {
                track
                    .get_stats()
                    .await
                    .unwrap()
                    .iter()
                    .map(|s| match s {
                        RtcStats::OutboundRtp(o) => o.sent.bytes_sent,
                        _ => 0,
                    })
                    .sum::<u64>()
            }
        };
        // Quanto saiu em 3 s, depois de dar tempo ao LiveKit de avisar (ele
        // espera 5 s antes de desligar uma camada).
        let rate = || async {
            tokio::time::sleep(Duration::from_secs(7)).await;
            let before = sent().await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            (sent().await - before) / 3
        };

        let ui = slint::Weak::<AppWindow>::default();
        let mut view = View::default();
        sync_subscriptions(&assiste, &view, &ui);
        let ninguem = rate().await;
        eprintln!("ninguém assistindo: {ninguem} bytes/s");

        view.screens.insert("mostra".into());
        sync_subscriptions(&assiste, &view, &ui);
        let assistindo = rate().await;
        eprintln!("assistindo: {assistindo} bytes/s");
        // E o vídeo chegou mesmo.
        let chegou = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(RoomEvent::TrackSubscribed { publication, .. }) = events.recv().await
                    && publication.source() == TrackSource::Screenshare
                {
                    break;
                }
            }
        })
        .await;
        assert!(
            chegou.is_ok(),
            "a tela não chegou para quem clicou em assistir"
        );

        view.screens.clear();
        sync_subscriptions(&assiste, &view, &ui);
        let largou = rate().await;
        eprintln!("parou de assistir: {largou} bytes/s");

        feed.abort();
        publisher.abort();
        // Muda, a faixa ainda manda quadros pretos (uns 10 KB/s, contra uns
        // 500 KB/s da tela de verdade); depois que o dynacast desliga, nada.
        assert!(
            ninguem < 20_000,
            "mandou {ninguem} bytes/s sem ninguém assistindo"
        );
        assert!(
            assistindo > 50_000,
            "mandou só {assistindo} bytes/s com alguém assistindo"
        );
        assert!(largou < 5_000, "mandou {largou} bytes/s depois de largarem");
    }

    #[test]
    fn eu_primeiro_e_ordem_nao_muda_ao_falar() {
        let t0 = Instant::now();
        let names: HashMap<String, String> = [("1", "zeca"), ("2", "Bia"), ("3", "ana")]
            .into_iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect();
        let mut speaking = Speaking::default();
        let order = |s: &Speaking| -> Vec<String> {
            people("1", &names, s, &HashSet::new(), &Status::default(), t0)
                .into_iter()
                .map(|p| p.name)
                .collect()
        };
        assert_eq!(order(&speaking), ["zeca", "ana", "Bia"]);
        speaking.update(set(&["2"]), t0);
        assert_eq!(order(&speaking), ["zeca", "ana", "Bia"]);
        assert!(
            people(
                "1",
                &names,
                &speaking,
                &HashSet::new(),
                &Status::default(),
                t0
            )[2]
            .speaking
        );
    }
}

/// Mede o som do microfone do jeito que a chamada manda (PlatformAudio,
/// faixa do aparelho, cifrada) e grava o que chega a quem ouve, já
/// decifrado e decodificado. Precisa de um LiveKit e de um PulseAudio com um
/// "null sink" `mic` cujo `.monitor` é o microfone padrão. Toca
/// `MOTHH_TESTE_ENTRADA` (wav) no `mic` e grava em `MOTHH_TESTE_GRAVACAO`.
///
/// Quem ouve fica com o volume em 0%: senão o cancelamento de eco do mesmo
/// processo vê a própria fala voltando pelo alto-falante e a corta.
#[cfg(test)]
mod qualidade {
    use super::*;
    use futures_util::StreamExt;
    use livekit::webrtc::audio_stream::native::NativeAudioStream;

    const RATE: u32 = 48_000;

    fn write_wav(path: &str, samples: &[i16]) {
        let mut out = Vec::with_capacity(44 + samples.len() * 2);
        let data = (samples.len() * 2) as u32;
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        for v in [16u32, 1 | (1 << 16), RATE, RATE * 2, 2 | (16 << 16)] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, out).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "precisa de um LiveKit e de um PulseAudio"]
    async fn grava_o_que_o_outro_ouve() {
        use std::time::Duration;

        let var = |name| std::env::var(name).unwrap_or_else(|_| panic!("falta {name}"));
        let url = var("MOTHH_LIVEKIT_URL");
        let api_key = var("MOTHH_LIVEKIT_KEY");
        let api_secret = var("MOTHH_LIVEKIT_SECRET");
        let input = var("MOTHH_TESTE_ENTRADA");
        let output = var("MOTHH_TESTE_GRAVACAO");
        let room_name = format!("qualidade-{}", uuid::Uuid::new_v4());
        let token = |who: &str| {
            livekit_api::access_token::AccessToken::with_api_key(&api_key, &api_secret)
                .with_identity(who)
                .with_grants(livekit_api::access_token::VideoGrants {
                    room_join: true,
                    room: room_name.clone(),
                    ..Default::default()
                })
                .to_jwt()
                .unwrap()
        };
        let key = sframe::MediaKey {
            epoch: 0,
            secret: vec![7; 32],
        };
        let room_options = || {
            let mut options = RoomOptions::default();
            options.encryption = Some(sframe::options(&key));
            options
        };

        crate::noise::set_level(
            if std::env::var("MOTHH_TESTE_RUIDO").as_deref() == Ok("0") {
                0
            } else {
                crate::noise::DEFAULT_LEVEL
            },
        );
        let audio = PlatformAudio::new().unwrap();
        let (fala, _) = Room::connect(&url, &token("fala"), room_options())
            .await
            .unwrap();
        let (ouve, mut events) = Room::connect(&url, &token("ouve"), room_options())
            .await
            .unwrap();
        // Como o app: o desvio da redução de ruído entra antes do microfone.
        assert!(crate::noise::install());
        let mic = LocalAudioTrack::create_audio_track("microfone", audio.rtc_source());
        fala.local_participant()
            .publish_track(LocalTrack::Audio(mic), mic_options())
            .await
            .unwrap();
        sframe::use_latest_key(&fala);
        sframe::use_latest_key(&ouve);
        let heard = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(RoomEvent::TrackSubscribed {
                    track: RemoteTrack::Audio(track),
                    ..
                }) = events.recv().await
                {
                    return track;
                }
            }
        })
        .await
        .unwrap();
        assert!(volume::apply(&heard.rtc_track(), volume::Kind::Voice, 0));
        let mut stream = NativeAudioStream::new(heard.rtc_track(), RATE as i32, 1);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let recording = tokio::spawn(async move {
            let mut samples = Vec::new();
            while let Ok(Some(frame)) =
                tokio::time::timeout(Duration::from_secs(1), stream.next()).await
            {
                samples.extend_from_slice(&frame.data);
                if samples.len() > RATE as usize * 60 {
                    break;
                }
            }
            samples
        });
        let played = tokio::task::spawn_blocking(move || {
            std::process::Command::new("paplay")
                .args(["--device=mic", &input])
                .status()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(played.success());
        tokio::time::sleep(Duration::from_secs(1)).await;
        drop(fala);
        assert!(
            crate::noise::seen() > 500,
            "o microfone não passou pelo filtro"
        );
        let samples = recording.await.unwrap();
        write_wav(&output, &samples);
        drop(ouve);
    }
}

/// A voz de quem mostra a tela continua chegando? Quem mostra manda um tom
/// contínuo como microfone (com as opções da chamada) e, com
/// `MOTHH_TESTE_TELA=1`, a tela 1080p mudando inteira a cada quadro, do
/// jeito que `publish_screen` publica. Quem assiste recebe tudo, cifrado, e
/// conta os pedaços de 100 ms em que o tom não chegou.
///
/// Para ver o efeito da rede, limite a subida com `tc` na porta UDP do
/// LiveKit antes de rodar (ver docs/diagnostico-chamada.md).
#[cfg(test)]
mod voz_com_tela {
    use super::*;
    use futures_util::StreamExt;
    use livekit::webrtc::audio_frame::AudioFrame;
    use livekit::webrtc::audio_stream::native::NativeAudioStream;
    use livekit::webrtc::prelude::{I420Buffer, VideoFrame, VideoRotation};
    use livekit::webrtc::stats::RtcStats;
    use std::time::Duration;

    const RATE: u32 = 48_000;

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "precisa de um LiveKit rodando"]
    async fn voz_continua_chegando() {
        let var = |name| std::env::var(name).unwrap_or_else(|_| panic!("falta {name}"));
        let url = var("MOTHH_LIVEKIT_URL");
        let api_key = var("MOTHH_LIVEKIT_KEY");
        let api_secret = var("MOTHH_LIVEKIT_SECRET");
        let with_screen = std::env::var("MOTHH_TESTE_TELA").as_deref() == Ok("1");
        let seconds: u64 = std::env::var("MOTHH_TESTE_SEGUNDOS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(30);
        let room_name = format!("voz-tela-{}", uuid::Uuid::new_v4());
        let token = |who: &str| {
            livekit_api::access_token::AccessToken::with_api_key(&api_key, &api_secret)
                .with_identity(who)
                .with_grants(livekit_api::access_token::VideoGrants {
                    room_join: true,
                    room: room_name.clone(),
                    ..Default::default()
                })
                .to_jwt()
                .unwrap()
        };
        let key = sframe::MediaKey {
            epoch: 0,
            secret: vec![7; 32],
        };
        let room_options = || {
            let mut options = RoomOptions::default();
            options.dynacast = true;
            options.encryption = Some(sframe::options(&key));
            options
        };
        let (mostra, _) = Room::connect(&url, &token("mostra"), room_options())
            .await
            .unwrap();
        let (assiste, mut events) = Room::connect(&url, &token("assiste"), room_options())
            .await
            .unwrap();

        // O "microfone": um tom de 440 Hz sem parar, em quadros de 10 ms.
        let mic_source = NativeAudioSource::new(AudioSourceOptions::default(), RATE, 1, 100);
        let mic = LocalAudioTrack::create_audio_track(
            "microfone",
            RtcAudioSource::Native(mic_source.clone()),
        );
        mostra
            .local_participant()
            .publish_track(LocalTrack::Audio(mic), mic_options())
            .await
            .unwrap();
        let tone = tokio::spawn(async move {
            let mut t = 0u64;
            loop {
                let samples: Vec<i16> = (0..RATE / 100)
                    .map(|i| {
                        let x = (t + u64::from(i)) as f32 / RATE as f32;
                        ((x * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16
                    })
                    .collect();
                t += u64::from(RATE / 100);
                let frame = AudioFrame {
                    data: samples.into(),
                    sample_rate: RATE,
                    num_channels: 1,
                    samples_per_channel: RATE / 100,
                };
                if mic_source.capture_frame(&frame).await.is_err() {
                    break;
                }
            }
        });

        let feed = if with_screen {
            let source = NativeVideoSource::new(
                VideoResolution {
                    width: screen::WIDTH,
                    height: screen::HEIGHT,
                },
                true,
            );
            let track =
                LocalVideoTrack::create_video_track("tela", RtcVideoSource::Native(source.clone()));
            mostra
                .local_participant()
                .publish_track(
                    LocalTrack::Video(track),
                    TrackPublishOptions {
                        source: TrackSource::Screenshare,
                        video_encoding: Some(screen::ENCODING),
                        simulcast: true,
                        simulcast_layers: Some(vec![screen::LOW_LAYER]),
                        degradation_preference: Some(DegradationPreference::Balanced),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            Some(tokio::spawn(async move {
                let mut n = 0u32;
                let mut tick = interval(Duration::from_millis(33));
                loop {
                    tick.tick().await;
                    let mut buffer = I420Buffer::new(screen::WIDTH, screen::HEIGHT);
                    let (y, _, _) = buffer.data_mut();
                    // Ruído que muda todo quadro: o pior caso para o codificador.
                    let mut seed = n.wrapping_mul(2_654_435_761) | 1;
                    for p in y.iter_mut() {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        *p = seed as u8;
                    }
                    n = n.wrapping_add(1);
                    source.capture_frame(&VideoFrame::new(VideoRotation::VideoRotation0, buffer));
                }
            }))
        } else {
            None
        };
        sframe::use_latest_key(&mostra);
        sframe::use_latest_key(&assiste);

        let heard = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(RoomEvent::TrackSubscribed {
                    track: RemoteTrack::Audio(track),
                    ..
                }) = events.recv().await
                {
                    return track;
                }
            }
        })
        .await
        .expect("a voz não chegou");
        let mut stream = NativeAudioStream::new(heard.rtc_track(), RATE as i32, 1);
        tokio::time::sleep(Duration::from_secs(3)).await;

        // Pedaços de 100 ms: com som ou mudos.
        let window = RATE as usize / 10;
        let (mut total, mut silent, mut buffer) = (0u32, 0u32, Vec::<i16>::new());
        let mut worst_gap = 0u32;
        let mut gap = 0u32;
        let started = Instant::now();
        let mut next_log = Duration::from_secs(5);
        while started.elapsed() < Duration::from_secs(seconds) {
            let Ok(Some(frame)) = tokio::time::timeout(Duration::from_secs(1), stream.next()).await
            else {
                total += 10;
                silent += 10;
                gap += 10;
                worst_gap = worst_gap.max(gap);
                continue;
            };
            buffer.extend_from_slice(&frame.data);
            while buffer.len() >= window {
                let chunk: Vec<i16> = buffer.drain(..window).collect();
                let rms = (chunk.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>()
                    / window as f64)
                    .sqrt();
                total += 1;
                if rms < 1000.0 {
                    silent += 1;
                    gap += 1;
                    worst_gap = worst_gap.max(gap);
                } else {
                    gap = 0;
                }
            }
            if started.elapsed() >= next_log {
                next_log += Duration::from_secs(5);
                if let Ok(stats) = mostra.get_stats().await {
                    eprintln!(
                        "[{:>2}s] {}",
                        started.elapsed().as_secs(),
                        route_summary(&stats)
                    );
                }
                let inbound = heard.get_stats().await.unwrap_or_default();
                for s in inbound {
                    if let RtcStats::InboundRtp(r) = s {
                        eprintln!(
                            "      voz recebida: {} pacotes, {} perdidos, jitter {:.0} ms",
                            r.received.packets_received,
                            r.received.packets_lost,
                            r.received.jitter * 1000.0
                        );
                    }
                }
            }
        }
        tone.abort();
        if let Some(feed) = feed {
            feed.abort();
        }
        drop(mostra);
        drop(assiste);
        let pct = f64::from(silent) * 100.0 / f64::from(total.max(1));
        eprintln!(
            "tela {}: {silent} de {total} pedaços de 100 ms sem voz ({pct:.1}%), maior buraco {} ms",
            if with_screen { "ligada" } else { "desligada" },
            worst_gap * 100
        );
        assert!(pct < 5.0, "a voz falhou em {pct:.1}% do tempo");
    }
}
