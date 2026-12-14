#![allow(clippy::unwrap_used)]

#[path = "support/common.rs"]
mod common;

use std::sync::Arc;

use common::*;
use reqwest::{Method, StatusCode};
use senate_core::api::{
    self, ExternalBotSeatInfo, ExternalBotSeatsPage, SetCommitteeSeatPolicy, SetExternalBotSeat,
};
use senate_core::{
    Address, CommitteeSeatPolicy, EventId, ExternalBotSeat, ExternalBotSeatChange, Hub, Kind,
    Locale, NewEvent, Source, meta,
};
use senate_log::MemoryStore;
use serde_json::json;

const BOT: &str = "ou_bot";

async fn start() -> TestServer {
    TestServer::start_configured(Arc::new(MemoryStore::new()), |config| {
        config.roster.speaker = Some("senator::alice".parse().unwrap());
        config.locale = Locale::En;
    })
    .await
}

fn seat(alias: &str, bot_id: &str) -> ExternalBotSeat {
    ExternalBotSeat {
        platform: "feishu".into(),
        bot_id: bot_id.into(),
        alias: name(alias),
        display_name: None,
        duty: "answers inventory questions".into(),
        group_id: None,
        // Whatever the body says, the server records the person who asked.
        registered_by: name("carol"),
        generation: 99,
        expires_at: None,
        actions: Vec::new(),
        reply_timeout_secs: None,
    }
}

async fn put(server: &TestServer, token: &str, change: ExternalBotSeatChange) -> reqwest::Response {
    server
        .request(
            Method::PUT,
            &api::external_bot_seats_path(&committee()),
            token,
        )
        .json(&SetExternalBotSeat {
            change,
            id: EventId::new(),
        })
        .send()
        .await
        .unwrap()
}

fn bot_source(bot: &str) -> Source {
    Source {
        platform: "feishu".into(),
        group_id: "oc_group".into(),
        group_name: None,
        simulated: false,
        sender_is_bot: true,
        sender_bot_id: Some(bot.into()),
        simulated_by: None,
    }
}

fn guest(bot: &str) -> Address {
    format!("guest::feishu/{bot}").parse().unwrap()
}

fn bot_answer(bot: &str, root: senate_core::Seq, call: &str) -> NewEvent {
    NewEvent::new(committee(), Kind::Answer, Address::Speaker, "好的")
        .on_behalf_of(guest(bot))
        .in_thread(root)
        .with_source(bot_source(bot))
        .with_meta(meta::BOT_CALL_ID, json!(call))
}

#[tokio::test]
async fn bot_seats_are_registered_by_accountable_owners_with_generations_and_quota() {
    let server = start().await;
    // Something in the log so the committee exists.
    server.append("hello").await;

    let resp = put(
        &server,
        ALICE,
        ExternalBotSeatChange::Register(seat("ibot", BOT)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let info: ExternalBotSeatInfo = resp.json().await.unwrap();
    let ExternalBotSeatChange::Register(first) = info.change else {
        panic!("a registration");
    };
    assert_eq!(first.generation, 1);
    assert_eq!(first.registered_by, name("alice"));

    // Re-registering the same bot bumps its generation.
    let resp = put(
        &server,
        ALICE,
        ExternalBotSeatChange::Register(seat("ibot", BOT)),
    )
    .await;
    let info: ExternalBotSeatInfo = resp.json().await.unwrap();
    let ExternalBotSeatChange::Register(second) = info.change else {
        panic!("a registration");
    };
    assert_eq!(second.generation, 2);

    // Nobody who may not govern the committee, no reserved alias, no alias
    // that already names someone here.
    let resp = put(
        &server,
        BOB,
        ExternalBotSeatChange::Register(seat("other", "ou_2")),
    )
    .await;
    assert!(resp.status().is_client_error());
    let resp = put(
        &server,
        ALICE,
        ExternalBotSeatChange::Register(seat("speaker", "ou_2")),
    )
    .await;
    assert!(resp.status().is_client_error());
    for taken in ["bob", "ibot"] {
        let resp = put(
            &server,
            ALICE,
            ExternalBotSeatChange::Register(seat(taken, "ou_2")),
        )
        .await;
        assert!(resp.status().is_client_error(), "{taken}");
    }

    // The per-owner cap counts the bot seats one person answers for.
    let resp = server
        .request(
            Method::PUT,
            &api::committee_seat_policy_path(&committee()),
            ALICE,
        )
        .json(&SetCommitteeSeatPolicy {
            policy: Some(CommitteeSeatPolicy {
                max_seats_per_owner: Some(1),
                ..Default::default()
            }),
            id: EventId::new(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = put(
        &server,
        ALICE,
        ExternalBotSeatChange::Register(seat("two", "ou_2")),
    )
    .await;
    assert!(resp.status().is_client_error());
    // Re-registering the one already held stays within the cap.
    let resp = put(
        &server,
        ALICE,
        ExternalBotSeatChange::Register(seat("ibot", BOT)),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    let page: ExternalBotSeatsPage = server
        .request(
            Method::GET,
            &api::external_bot_seats_path(&committee()),
            BOB,
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.seats.len(), 1);
    assert_eq!(page.seats[0].generation, 3);

    let resp = put(
        &server,
        ALICE,
        ExternalBotSeatChange::Unseat {
            platform: "feishu".into(),
            bot_id: BOT.into(),
            by: name("carol"),
        },
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let fold = server
        .running
        .hub
        .external_bot_seats(&committee())
        .await
        .unwrap();
    assert_eq!(fold.seats().count(), 0);
    assert_eq!(fold.next_generation("feishu", BOT), 4);

    // The same meta from anyone but the server seats nobody.
    let mut forged = ExternalBotSeatChange::Register(seat("forged", "ou_f")).event(
        committee(),
        EventId::new(),
        String::new(),
    );
    forged.from = Address::Speaker;
    server.running.hub.append(forged).await.unwrap();
    let fold = server
        .running
        .hub
        .external_bot_seats(&committee())
        .await
        .unwrap();
    assert_eq!(fold.seats().count(), 0);
    let mut by_senator = ExternalBotSeatChange::Register(seat("forged", "ou_f")).event(
        committee(),
        EventId::new(),
        String::new(),
    );
    by_senator.from = person_addr("bob");
    let resp = server.post_event(BOB, &by_senator).await;
    assert!(resp.status().is_client_error() || resp.status().is_success());
    let fold = server
        .running
        .hub
        .external_bot_seats(&committee())
        .await
        .unwrap();
    assert_eq!(fold.seats().count(), 0);
    server.running.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_a_solicited_bot_answer_is_recorded() {
    let server = start().await;
    let hub = &server.running.hub;
    let call = "bc0123456789ab";
    // The Speaker's call to the bot, carrying its call id.
    let root = hub
        .append(
            NewEvent::new(committee(), Kind::Question, Address::Speaker, "库存多少？")
                .to(guest(BOT))
                .on_behalf_of(person_addr("alice"))
                .with_meta(meta::BOT_CALL_ID, json!(call)),
        )
        .await
        .unwrap()
        .event;

    let refused = |result: Result<senate_core::Appended, senate_core::HubError>, why: &str| {
        let error = result.expect_err(why).to_string();
        assert!(
            error.contains("unsolicited external bot answers are refused")
                || error.contains("external bots may only ask questions"),
            "{why}: {error}"
        );
    };
    refused(
        hub.append(bot_answer(BOT, root.seq, "bcffffffffffff"))
            .await,
        "a wrong call id",
    );
    refused(
        hub.append(bot_answer("ou_other", root.seq, call)).await,
        "another bot",
    );
    refused(
        hub.append(bot_answer(BOT, root.seq, call).with_meta(meta::STATUS, json!({})))
            .await,
        "a state key smuggled in",
    );
    let note = server.append("no call").await;
    refused(
        hub.append(bot_answer(BOT, note.seq, call)).await,
        "an unsolicited answer",
    );

    let answer = hub
        .append(bot_answer(BOT, root.seq, call))
        .await
        .unwrap()
        .event;
    assert_eq!(answer.on_behalf_of, Some(guest(BOT)));
    assert!(answer.source.as_ref().is_some_and(|s| s.sender_is_bot));
    assert!(!answer.from.may_change_state() || answer.from == Address::Speaker);

    // A call made by a Speaker dispatch inside the thread counts too.
    let quiet_root = hub
        .append(
            NewEvent::new(committee(), Kind::Question, Address::Speaker, "再问一次")
                .to(guest(BOT))
                .on_behalf_of(person_addr("alice")),
        )
        .await
        .unwrap()
        .event;
    refused(
        hub.append(bot_answer(BOT, quiet_root.seq, "bc00000000aaaa"))
            .await,
        "no call in the thread yet",
    );
    hub.append(
        NewEvent::new(committee(), Kind::Note, Address::Speaker, "call")
            .to(guest(BOT))
            .in_thread(quiet_root.seq)
            .with_meta(meta::BOT_CALL_ID, json!("bc00000000aaaa")),
    )
    .await
    .unwrap();
    hub.append(bot_answer(BOT, quiet_root.seq, "bc00000000aaaa"))
        .await
        .unwrap();
    server.running.shutdown().await.unwrap();
}
