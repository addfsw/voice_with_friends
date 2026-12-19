//! Подключение по коду приглашения на localhost: свой STUN-сервер, почтовый
//! ящик в памяти. NAT здесь нет — настоящая пробивка проверяется на стенде
//! (`scripts/nat-lab.sh`), а тут — вся логика встречи и подключения.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::timeout;
use vwf_nat::invite::Invite;
use vwf_nat::mailbox::Mailbox;
use vwf_nat::rendezvous::HostRendezvous;
use vwf_nat::socket::NatSocket;

/// Общий STUN-сервер на отдельном потоке: безопасно вызывается из параллельных тестов.
fn ensure_stun_server() -> SocketAddr {
    static STUN: std::sync::OnceLock<SocketAddr> = std::sync::OnceLock::new();
    *STUN.get_or_init(|| {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        unsafe { std::env::set_var("VWF_STUN_SERVERS", addr.to_string()) };
        std::thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while let Ok((len, from)) = socket.recv_from(&mut buf) {
                if let Some(id) = vwf_nat::stun::request_id(&buf[..len]) {
                    let _ = socket.send_to(&vwf_nat::stun::binding_response(&id, from), from);
                }
            }
        });
        addr
    })
}

fn parse_join_id(text: &str) -> Option<u64> {
    if !text.contains("\"t\":\"join\"") {
        return None;
    }
    let after = text.split("\"id\":").nth(1)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Простейший UDP-прокси, задерживающий пакеты к настоящему хосту, чтобы
/// сервер-ловушка гарантированно отвечал быстрее.
async fn start_delayed_proxy(target: SocketAddr, delay: Duration) -> SocketAddr {
    let proxy = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = proxy.local_addr().unwrap();
    let upstream = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let client_addr = Arc::new(std::sync::Mutex::new(None::<SocketAddr>));

    let proxy_in = proxy.clone();
    let upstream_in = upstream.clone();
    let client_in = client_addr.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((len, from)) = proxy_in.recv_from(&mut buf).await {
            *client_in.lock().unwrap() = Some(from);
            let data = buf[..len].to_vec();
            let upstream = upstream_in.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = upstream.send_to(&data, target).await;
            });
        }
    });

    tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        while let Ok((len, _)) = upstream.recv_from(&mut buf).await {
            let client = *client_addr.lock().unwrap();
            if let Some(client) = client {
                let _ = proxy.send_to(&buf[..len], client).await;
            }
        }
    });
    addr
}

#[tokio::test]
async fn guest_joins_by_invite_code() {
    let _stun = ensure_stun_server();

    let mailbox = Mailbox::loopback_for_tests();
    let socket = NatSocket::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let server = vwf_server::Server::bind_with_socket(
        vwf_server::Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            echo: true,
            data_dir: None,
            name: "Комната".into(),
            discovery: None,
            admin_token: None,
        },
        Some(socket.clone() as Arc<dyn quinn::AsyncUdpSocket>),
    )
    .unwrap();
    let fingerprint = server.fingerprint().to_string();
    tokio::spawn(server.run());

    let invite = Invite::new(vwf_nat::new_room_id(), &fingerprint);
    let host = HostRendezvous::start(socket, mailbox.clone(), invite.topic());
    // Хост сначала узнаёт свой внешний адрес.
    timeout(Duration::from_secs(5), async {
        while host.status().public.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("хост не узнал свой адрес");

    // Проверка из списка недавних: хост отвечает, а комнаты без хоста нет.
    use vwf_client::net::{Availability, probe_invite};
    let wait = Duration::from_secs(3);
    for ask in [false, true] {
        assert_eq!(probe_invite(&invite.encode(), &mailbox, ask, wait).await, Availability::Online);
    }
    let closed = Invite::new(vwf_nat::new_room_id(), &fingerprint).encode();
    for ask in [false, true] {
        assert_eq!(
            probe_invite(&closed, &mailbox, ask, Duration::from_millis(300)).await,
            Availability::Offline
        );
    }
    assert_eq!(host.status().guests, 0, "проверка — не вход в комнату");

    let session = timeout(
        Duration::from_secs(15),
        vwf_client::net::connect_invite(&invite.encode(), "Гость", None, &mailbox),
    )
    .await
    .expect("подключение по коду зависло")
    .unwrap();
    assert_eq!(session.fingerprint, fingerprint);
    assert_eq!(host.status().guests, 1);

    // Голос ходит (у сервера включено эхо).
    let rx = session.voice_receiver();
    for seq in 0..5 {
        session.voice_sender().send(seq, b"hello");
    }
    let (_, _, opus) = timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    assert_eq!(&opus[..], b"hello");

    // Код с чужим отпечатком: найти хоста получится, но подключиться — нет.
    let forged = Invite { fingerprint: "00:".repeat(31) + "00", ..invite };
    let error = vwf_client::net::connect_invite(&forged.encode(), "Гость", None, &mailbox)
        .await
        .err()
        .expect("подмена не замечена");
    assert!(error.downcast_ref::<vwf_client::net::CertificateChanged>().is_some(), "{error:#}");

    // Хост закрыл комнату — гости видят это сразу, не дожидаясь, пока
    // устареет последний `Alive`.
    drop(host);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(probe_invite(&invite.encode(), &mailbox, false, wait).await, Availability::Offline);
}

#[tokio::test]
async fn wrong_cert_candidate_does_not_abort_real_host() {
    let _stun = ensure_stun_server();

    let decoy = vwf_server::Server::bind(vwf_server::Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        echo: false,
        data_dir: None,
        name: "Ловушка".into(),
        discovery: None,
        admin_token: None,
    })
    .unwrap();
    let decoy_addr = decoy.local_addr().unwrap();
    tokio::spawn(decoy.run());

    let real = vwf_server::Server::bind(vwf_server::Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        echo: true,
        data_dir: None,
        name: "Настоящая".into(),
        discovery: None,
        admin_token: None,
    })
    .unwrap();
    let real_addr = real.local_addr().unwrap();
    let real_fp = real.fingerprint().to_string();
    tokio::spawn(real.run());

    let slow_real_addr = start_delayed_proxy(real_addr, Duration::from_millis(150)).await;

    let mailbox = Mailbox::loopback_for_tests();
    let invite = Invite::new(vwf_nat::new_room_id(), &real_fp);
    let topic = invite.topic();
    let responder_mailbox = mailbox.clone();
    let responder_topic = topic.clone();
    tokio::spawn(async move {
        let mut sub = responder_mailbox.subscribe(&responder_topic);
        while let Some(event) = sub.recv().await {
            if let vwf_nat::mailbox::MailboxEvent::Message(text) = event
                && let Some(id) = parse_join_id(&text)
            {
                let reply = format!(
                    r#"{{"t":"host","reply_to":{id},"public":"{slow_real_addr}","local":["{decoy_addr}"],"mapped":null}}"#
                );
                let _ = responder_mailbox.publish(&responder_topic, &reply).await;
            }
        }
    });

    let session = timeout(
        Duration::from_secs(10),
        vwf_client::net::connect_invite(&invite.encode(), "Гость", None, &mailbox),
    )
    .await
    .expect("подключение зависло")
    .expect("быстрая ловушка с чужим сертификатом не должна прерывать вход к настоящему хосту");
    assert_eq!(session.fingerprint, real_fp);
    assert_eq!(session.address, slow_real_addr);
    session.close().await;
}
