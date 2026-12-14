//! Um mothh só por perfil.
//!
//! Fechar no "X" deixa o app na bandeja; clicar no atalho de novo abria um
//! segundo mothh com a mesma conta e o mesmo aparelho. Os dois guardavam o
//! estado dos grupos cifrados no mesmo arquivo, cada um com a sua cópia na
//! memória: um apagava o que o outro salvou, o aparelho perdia a época do
//! grupo e as mensagens passavam a chegar como "[cifrada]".
//!
//! Agora o primeiro trava `<perfil>.instancia.lock` e escuta numa porta
//! local (anotada em `<perfil>.instancia.porta`). O segundo acha a trava,
//! pede ao primeiro para mostrar a janela e sai.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

const SHOW: &[u8] = b"mostrar";

/// O que [`start`] decidiu.
pub enum Start {
    /// Somos o único: guarde o `Instance` vivo até o fim.
    First(Instance),
    /// Já havia outro, e ele foi avisado para aparecer: saia.
    AlreadyRunning,
}

pub struct Instance {
    _lock: Option<File>,
    listener: Option<TcpListener>,
}

fn files(profile: &str) -> Option<(PathBuf, PathBuf)> {
    Some((
        crate::session::profile_file(profile, "instancia.lock")?,
        crate::session::profile_file(profile, "instancia.porta")?,
    ))
}

/// Trava o perfil, ou avisa o mothh que já está aberto nele.
pub fn start(profile: &str) -> Start {
    let none = Instance {
        _lock: None,
        listener: None,
    };
    let Some((lock_path, port_path)) = files(profile) else {
        return Start::First(none);
    };
    if let Some(dir) = lock_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let Ok(lock) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
    else {
        return Start::First(none);
    };
    // O outro pode estar saindo (atualização): tenta por alguns segundos.
    for _ in 0..20 {
        match lock.try_lock() {
            Ok(()) => {
                let listener = TcpListener::bind(("127.0.0.1", 0)).ok();
                if let Some(port) = listener
                    .as_ref()
                    .and_then(|l| l.local_addr().ok())
                    .map(|a| a.port())
                {
                    let _ = std::fs::write(&port_path, port.to_string());
                }
                return Start::First(Instance {
                    _lock: Some(lock),
                    listener,
                });
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                if ask_to_show(&port_path) {
                    return Start::AlreadyRunning;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(std::fs::TryLockError::Error(err)) => {
                eprintln!("trava do perfil: {err}");
                return Start::First(none);
            }
        }
    }
    // Travado, mas ninguém responde: abre assim mesmo, melhor que não abrir.
    eprintln!("trava do perfil: outro mothh parece aberto mas não respondeu; abrindo assim mesmo");
    Start::First(none)
}

fn ask_to_show(port_path: &PathBuf) -> bool {
    let Some(port) = std::fs::read_to_string(port_path)
        .ok()
        .and_then(|p| p.trim().parse::<u16>().ok())
    else {
        return false;
    };
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    match TcpStream::connect_timeout(&address, Duration::from_secs(1)) {
        Ok(mut stream) => stream.write_all(SHOW).is_ok(),
        Err(_) => false,
    }
}

impl Instance {
    /// Atende os pedidos de "mostrar a janela" de quem tentar abrir de novo.
    pub fn listen(&mut self, show: impl Fn() + Send + 'static) {
        let Some(listener) = self.listener.take() else {
            return;
        };
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut buffer = [0u8; 16];
                let read = stream.read(&mut buffer).unwrap_or(0);
                if &buffer[..read] == SHOW {
                    show();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn segundo_mothh_chama_o_primeiro_e_sai() {
        let profile = format!("teste-instancia-{}", uuid::Uuid::new_v4().simple());
        let Start::First(mut first) = start(&profile) else {
            panic!("o primeiro abre")
        };
        let shown = Arc::new(AtomicBool::new(false));
        let flag = shown.clone();
        first.listen(move || flag.store(true, Ordering::SeqCst));
        assert!(matches!(start(&profile), Start::AlreadyRunning));
        for _ in 0..50 {
            if shown.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(shown.load(Ordering::SeqCst), "o primeiro mostrou a janela");
        drop(first);
        // Fechado o primeiro, abre de novo normalmente.
        assert!(matches!(start(&profile), Start::First(_)));
        if let Some((lock, port)) = files(&profile) {
            let _ = std::fs::remove_file(lock);
            let _ = std::fs::remove_file(port);
        }
    }
}
