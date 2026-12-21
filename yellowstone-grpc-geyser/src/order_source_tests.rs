use super::*;
use crate::{
    order_protocol::request_digest,
    order_stream::{BankGroup, GroupBoundary},
    plugin::{filter::fixtures, message::MessageSlot},
};
use prost::Message as _;
use prost_types::Timestamp;
use yellowstone_grpc_proto::prelude::{
    subscribe_update::UpdateOneof, SubscribeRequestFilterAccounts,
    SubscribeRequestFilterBlocksMeta, SubscribeRequestFilterSlots,
    SubscribeRequestFilterTransactions, SubscribeRequestOrderClose, SubscribeRequestOrderWrites,
};
fn request(b: bool) -> SubscribeRequest {
    let key = Pubkey::new_from_array([1; 32]).to_string();
    let mut r = SubscribeRequest {
        commitment: Some(1),
        accounts: HashMap::from([(
            "accounts".into(),
            SubscribeRequestFilterAccounts {
                account: vec![key],
                include_owner_rejected: Some(true),
                ..Default::default()
            },
        )]),
        transactions: HashMap::from([(
            "full".into(),
            SubscribeRequestFilterTransactions {
                include_pre_accounts: Some(true),
                ..Default::default()
            },
        )]),
        transactions_status: HashMap::from([(
            "status".into(),
            SubscribeRequestFilterTransactions::default(),
        )]),
        slots: HashMap::from([(
            "slots".into(),
            SubscribeRequestFilterSlots {
                interslot_updates: Some(true),
                ..Default::default()
            },
        )]),
        blocks_meta: HashMap::from([("meta".into(), SubscribeRequestFilterBlocksMeta {})]),
        ..Default::default()
    };
    if b {
        let mut order = SubscribeRequestOrderWrites {
            protocol_version: Some(1),
            request_version: Some(1),
            tracked_keys: vec![vec![1; 32]],
            ..Default::default()
        };
        order.request_sha256 = request_digest(&order);
        r.order_writes = Some(order);
    }
    r
}
fn filter(r: &SubscribeRequest) -> Filter {
    Filter::new(r, &FilterLimits::default(), &mut fixtures::filter_names()).expect("valid filter")
}
type Client = (
    mpsc::UnboundedSender<ClientRequest<(Option<u64>, Filter)>>,
    LoadAwareReceiver<TonicResult<FilteredUpdate>>,
    tokio::task::JoinHandle<()>,
);
fn spawn(broadcast: SubscriberChannels) -> Client {
    let (tx, rx) = mpsc::unbounded_channel();
    let (out, stream) = load_aware_channel(1024, WeightScales::default());
    let session = ClientSession::new(
        0,
        Some("order-test".into()),
        "order-test".into(),
        CancellationToken::new(),
        None,
    );
    let handle = tokio::spawn(GrpcService::client_loop(
        session,
        out,
        rx,
        None,
        broadcast,
        None,
        TaskTracker::new(),
        None,
    ));
    (tx, stream, handle)
}
async fn read(rx: &mut LoadAwareReceiver<TonicResult<FilteredUpdate>>) -> FilteredUpdate {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("client response deadline")
        .expect("stream open")
        .expect("A transport healthy")
}
async fn install(
    c: &mut Client,
    r: &SubscribeRequest,
) -> Option<yellowstone_grpc_proto::prelude::SubscribeUpdateOrderCoverageAck> {
    c.0.send(Ok((None, filter(r)))).expect("request accepted");
    assert!(matches!(
        read(&mut c.1).await.message,
        FilteredUpdateOneof::OwnerRejectExemption(_)
    ));
    if r.order_writes.is_some() {
        let Some(UpdateOneof::OrderCoverageAck(ack)) =
            read(&mut c.1).await.as_subscribe_update().update_oneof
        else {
            panic!("B ack");
        };
        Some(ack)
    } else {
        None
    }
}
fn group_content(slot: u64, large: bool) -> Vec<Message> {
    let keys = vec![
        Pubkey::new_from_array([1; 32]),
        Pubkey::new_from_array([2; 32]),
        Pubkey::new_from_array([3; 32]),
    ];
    let mut a = fixtures::message_account(fixtures::account_info(
        keys[0],
        keys[1],
        vec![7; 8],
        1,
        None,
    ));
    Arc::make_mut(&mut a).slot = slot;
    Arc::make_mut(&mut a).bank_id = Some(slot);
    let mut tx = fixtures::message_transaction(
        solana_signature::Signature::from([9; 64]),
        keys,
        false,
        Default::default(),
    );
    let txm = Arc::make_mut(&mut tx);
    txm.slot = slot;
    txm.bank_id = slot;
    txm.transaction.index = 0;
    txm.transaction.transaction = yellowstone_grpc_proto::prelude::Transaction {
        signatures: vec![vec![9; 64]],
        message: Some(yellowstone_grpc_proto::prelude::Message {
            header: Some(yellowstone_grpc_proto::prelude::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            }),
            account_keys: vec![vec![1; 32], vec![2; 32], vec![3; 32]],
            recent_blockhash: vec![0; 32],
            instructions: vec![yellowstone_grpc_proto::prelude::CompiledInstruction {
                program_id_index: 2,
                accounts: vec![0, 1],
                data: if large { vec![5; 4096] } else { vec![] },
            }],
            ..Default::default()
        }),
    };
    vec![Message::Account(a), Message::Transaction(tx)]
}
fn begin(b: &SubscriberChannels, slot: u64, large: bool) {
    b.observe_callback(slot);
    b.order_integrity.register_bank((slot, slot));
    b.send_group(
        CommitmentLevel::Confirmed,
        Arc::new(group_content(slot, large)),
        Some(GroupBoundary::Begin(BankGroup {
            slot,
            bank_id: slot,
            observed: 1,
            executed: 1,
            valid: true,
            resource_limit: false,
            source_after_seal: false,
        })),
    );
}
fn meta(b: &SubscriberChannels, slot: u64) {
    let mut m = fixtures::message_block_meta(slot);
    Arc::make_mut(&mut m).block_meta.bank_id = slot;
    Arc::make_mut(&mut m).block_meta.executed_transaction_count = 1;
    b.send(
        CommitmentLevel::Confirmed,
        Arc::new(vec![Message::BlockMeta(m)]),
    );
}
fn end(b: &SubscriberChannels, slot: u64) {
    let m = fixtures::message_slot(slot, SlotStatus::Confirmed);
    b.send_group(
        CommitmentLevel::Confirmed,
        Arc::new(vec![Message::Slot(Arc::new(m))]),
        Some(GroupBoundary::End {
            slot,
            bank_id: slot,
        }),
    );
}
#[tokio::test]
async fn old_wire_projection_and_full_status_order_are_byte_identical_with_b_on() {
    let b = SubscriberChannels::new(64, 64, 64);
    let mut off = spawn(b.clone());
    let mut on = spawn(b.clone());
    install(&mut off, &request(false)).await;
    install(&mut on, &request(true)).await;
    begin(&b, 10, false);
    // An independent interslot producer interleaves between the original batches.
    b.send(
        CommitmentLevel::Confirmed,
        Arc::new(vec![Message::Slot(Arc::new(fixtures::message_slot(
            11,
            SlotStatus::CreatedBank,
        )))]),
    );
    meta(&b, 10);
    end(&b, 10);
    let mut old_off = Vec::new();
    for _ in 0..6 {
        old_off.push(read(&mut off.1).await.encode_to_vec());
    }
    let mut old_on = Vec::new();
    let mut kinds = Vec::new();
    for _ in 0..8 {
        let u = read(&mut on.1).await;
        let wire = u.as_subscribe_update();
        kinds.push(match wire.update_oneof {
            Some(UpdateOneof::TransactionOrder(_)) => "order",
            Some(UpdateOneof::OrderSlotSeal(_)) => "seal",
            Some(UpdateOneof::Transaction(_)) => "full",
            Some(UpdateOneof::TransactionStatus(_)) => "status",
            _ => "old",
        });
        if !matches!(u.message, FilteredUpdateOneof::Order(_)) {
            old_on.push(u.encode_to_vec());
        }
    }
    assert_eq!(
        old_on, old_off,
        "all legacy filters, timestamps and metadata retain exact wire bytes"
    );
    assert_eq!(&kinds[1..4], &["full", "status", "order"]);
    assert_eq!(kinds.last(), Some(&"seal"));
    off.2.abort();
    on.2.abort();
}
#[tokio::test]
async fn b_credit_failure_keeps_a_alive_and_never_sends_normal_seal() {
    let mut b = SubscriberChannels::new(64, 64, 64);
    b.order_integrity = Arc::new(crate::order_integrity::OrderIntegrity::new(
        crate::plugin::filter::limits::FilterLimitsOrder {
            queue_bytes: 700,
            ..Default::default()
        },
    ));
    let mut c = spawn(b.clone());
    install(&mut c, &request(true)).await;
    begin(&b, 10, true);
    meta(&b, 10);
    end(&b, 10);
    let mut gap = false;
    let mut old = 0;
    for _ in 0..6 {
        let u = read(&mut c.1).await;
        match u.as_subscribe_update().update_oneof {
            Some(UpdateOneof::OrderGap(g)) => {
                assert_eq!(g.reason, Some(6));
                gap = true;
            }
            Some(UpdateOneof::OrderSlotSeal(_) | UpdateOneof::OrderEpochSeal(_)) => {
                panic!("B cannot seal after failure")
            }
            _ => old += 1,
        }
    }
    assert!(gap);
    assert_eq!(old, 5);
    assert!(!c.2.is_finished());
    b.send(
        CommitmentLevel::Confirmed,
        Arc::new(vec![Message::Slot(Arc::new(fixtures::message_slot(
            12,
            SlotStatus::CreatedBank,
        )))]),
    );
    assert!(matches!(
        read(&mut c.1).await.message,
        FilteredUpdateOneof::Slot(_)
    ));
    c.2.abort();
}
#[tokio::test]
async fn closed_epoch_is_revoked_by_late_source_notice_while_a_continues() {
    let b = SubscriberChannels::new(64, 64, 64);
    let mut c = spawn(b.clone());
    let ack = install(&mut c, &request(true)).await.expect("ack");
    begin(&b, 10, false);
    meta(&b, 10);
    end(&b, 10);
    for _ in 0..7 {
        read(&mut c.1).await;
    }
    let close = SubscribeRequest {
        order_close: Some(SubscribeRequestOrderClose {
            context: ack.context.clone(),
            tracked_keys_sha256: ack.tracked_keys_sha256,
        }),
        ..Default::default()
    };
    c.0.send(Ok((None, Filter::order_control(close))))
        .expect("close request");
    assert!(matches!(
        read(&mut c.1).await.as_subscribe_update().update_oneof,
        Some(UpdateOneof::OrderEpochSeal(_))
    ));
    b.order_integrity.note_late((10, 10)); // No following broadcast: idle deadline observes the sticky notice.
    let Some(UpdateOneof::OrderGap(gap)) = read(&mut c.1).await.as_subscribe_update().update_oneof
    else {
        panic!("historical gap");
    };
    assert_eq!(gap.reason, Some(7));
    assert_eq!(gap.context, ack.context);
    b.send(
        CommitmentLevel::Confirmed,
        Arc::new(vec![Message::Slot(Arc::new(fixtures::message_slot(
            12,
            SlotStatus::CreatedBank,
        )))]),
    );
    assert!(matches!(
        read(&mut c.1).await.message,
        FilteredUpdateOneof::Slot(_)
    ));
    c.2.abort();
}
#[tokio::test]
async fn saturated_control_reserve_retries_revocation_without_normal_seal_or_a_starvation() {
    let (a, mut rx) = load_aware_channel(1, WeightScales::default());
    let q = OrderQueue::new(
        &a,
        &crate::plugin::filter::limits::FilterLimitsOrder {
            control_bytes: 4096,
            ..Default::default()
        },
    );
    let reject = crate::order_protocol::control(UpdateOneof::OrderRejected(
        yellowstone_grpc_proto::prelude::SubscribeUpdateOrderRejected {
            source_stream_id: vec![1; 16],
            reason: Some(1),
            detail: "x".repeat(1024),
            ..Default::default()
        },
    ));
    let mut queued = 0;
    while q.send(reject.clone()).is_ok() {
        queued += 1;
    }
    assert!(queued > 0);
    let gap = crate::order_protocol::control(UpdateOneof::OrderGap(
        yellowstone_grpc_proto::prelude::SubscribeUpdateOrderGap {
            next_source_seq: Some(0),
            reason: Some(7),
            detail: "late".repeat(256),
            ..Default::default()
        },
    ));
    q.send(gap).expect("bounded pending revocation");
    assert!(!q.pending_gap.lock().expect("pending lock").is_empty());
    a.try_send(Ok(FilteredUpdate::new_empty(FilteredUpdateOneof::ping())))
        .expect("A has original capacity");
    for _ in 0..queued {
        read(&mut rx).await;
    }
    q.flush();
    assert!(q.pending_gap.lock().expect("pending lock").is_empty());
    assert!(matches!(
        read(&mut rx).await.message,
        FilteredUpdateOneof::Ping
    ));
    assert!(matches!(
        read(&mut rx).await.as_subscribe_update().update_oneof,
        Some(UpdateOneof::OrderGap(_))
    ));
}

#[tokio::test]
async fn replace_and_close_at_each_original_batch_gap_keep_bank_atomic() {
    for closing in [false, true] {
        for gap in 0..3 {
            let b = SubscriberChannels::new(64, 64, 64);
            let mut c = spawn(b.clone());
            let initial = install(&mut c, &request(true)).await.expect("initial ack");
            if gap > 0 {
                begin(&b, 10, false);
                for _ in 0..4 {
                    read(&mut c.1).await;
                }
                if gap == 2 {
                    meta(&b, 10);
                    read(&mut c.1).await;
                }
            }
            if closing {
                c.0.send(Ok((
                    None,
                    Filter::order_control(SubscribeRequest {
                        order_close: Some(SubscribeRequestOrderClose {
                            context: initial.context.clone(),
                            tracked_keys_sha256: initial.tracked_keys_sha256.clone(),
                        }),
                        ..Default::default()
                    }),
                )))
                .expect("close");
                for _ in 0..16 {
                    tokio::task::yield_now().await;
                }
            } else {
                let mut r = request(true);
                let keys = vec![vec![1; 32], vec![2; 32]];
                r.accounts
                    .get_mut("accounts")
                    .expect("accounts")
                    .account
                    .push(Pubkey::new_from_array([2; 32]).to_string());
                let order = r.order_writes.as_mut().expect("order request");
                order.request_version = Some(2);
                order.previous_epoch = Some(
                    initial
                        .context
                        .as_ref()
                        .expect("context")
                        .source_epoch
                        .clone(),
                );
                order.tracked_keys = keys;
                order.request_sha256 = request_digest(order);
                c.0.send(Ok((None, filter(&r)))).expect("replace");
                assert!(matches!(
                    read(&mut c.1).await.message,
                    FilteredUpdateOneof::OwnerRejectExemption(_)
                ));
            }
            if gap > 0 {
                if gap == 1 {
                    meta(&b, 10);
                }
                end(&b, 10);
                for i in 0..(if gap == 1 { 3 } else { 2 }) {
                    let u = read(&mut c.1).await;
                    if i == (if gap == 1 { 2 } else { 1 }) {
                        assert!(
                            matches!(
                                u.as_subscribe_update().update_oneof,
                                Some(UpdateOneof::OrderSlotSeal(_))
                            ),
                            "old group must seal before any scope control"
                        );
                    }
                }
            }
            let Some(UpdateOneof::OrderEpochSeal(seal)) =
                read(&mut c.1).await.as_subscribe_update().update_oneof
            else {
                panic!("old epoch seal at gap {gap}");
            };
            assert_eq!(seal.reason, Some(if closing { 2 } else { 1 }));
            if !closing {
                let Some(UpdateOneof::OrderCoverageAck(ack)) =
                    read(&mut c.1).await.as_subscribe_update().update_oneof
                else {
                    panic!("new full-scope ack");
                };
                assert_eq!(ack.keys.len(), 2);
                assert_eq!(
                    ack.keys[0].active_from_slot,
                    initial.keys[0].active_from_slot
                );
                assert_eq!(
                    ack.previous_epoch,
                    initial.context.as_ref().map(|c| c.source_epoch.clone())
                );
            }
            begin(&b, 20, false);
            meta(&b, 20);
            end(&b, 20);
            let mut seq = None;
            for _ in 0..(if closing { 5 } else { 7 }) {
                let u = read(&mut c.1).await;
                if let Some(UpdateOneof::TransactionOrder(order)) =
                    u.as_subscribe_update().update_oneof
                {
                    seq = order.source_seq;
                }
                if closing {
                    assert!(
                        !matches!(u.message, FilteredUpdateOneof::Order(_)),
                        "A continues after B close"
                    );
                }
            }
            if !closing {
                assert_eq!(seq, Some(0));
            }
            c.2.abort();
        }
    }
}

#[tokio::test]
async fn startup_rejects_b_explicitly_and_preserves_independent_a_filter() {
    let (tx, mut requests) = mpsc::unbounded_channel();
    let (stream, mut rx) = load_aware_channel(1024, WeightScales::default());
    let b = LazyOrderQueue::new(&stream, &Default::default());
    let cancellation = CancellationToken::new();
    let mut session = ClientSession::new(
        0,
        Some("snapshot".into()),
        "snapshot".into(),
        cancellation.clone(),
        None,
    );
    let (snapshot_tx, snapshot_rx) = crossbeam_channel::unbounded();
    drop(snapshot_tx);
    tx.send(Ok((None, filter(&request(true)))))
        .expect("startup request");
    GrpcService::client_loop_snapshot(
        &mut session,
        stream,
        &mut requests,
        snapshot_rx,
        cancellation,
        &b,
    )
    .await
    .expect("A snapshot still completes");
    assert!(matches!(
        read(&mut rx).await.as_subscribe_update().update_oneof,
        Some(UpdateOneof::OrderRejected(_))
    ));
    assert!(!session.order.has_active());
    let account = group_content(10, false).remove(0);
    assert_eq!(
        session
            .filter
            .get_updates(&account, Some(CommitmentLevel::Confirmed))
            .len(),
        1,
        "A account subscription remains installed"
    );
}

#[tokio::test]
async fn legacy_latest_request_coalescing_is_preserved_without_b() {
    let b = SubscriberChannels::new(64, 64, 64);
    let (tx, requests) = mpsc::unbounded_channel();
    let (stream, mut rx) = load_aware_channel(64, WeightScales::default());
    let session = ClientSession::new(
        0,
        Some("coalesce".into()),
        "coalesce".into(),
        CancellationToken::new(),
        None,
    );
    // Queue both before starting the consumer; the legacy branch must install only the latest.
    tx.send(Ok((None, filter(&request(false)))))
        .expect("first request");
    let mut latest = request(false);
    latest
        .accounts
        .get_mut("accounts")
        .expect("account filter")
        .account = vec![Pubkey::new_from_array([2; 32]).to_string()];
    tx.send(Ok((None, filter(&latest))))
        .expect("latest request");
    let handle = tokio::spawn(GrpcService::client_loop(
        session,
        stream,
        requests,
        None,
        b.clone(),
        None,
        TaskTracker::new(),
        None,
    ));
    let Some(UpdateOneof::OwnerRejectExemption(owner)) =
        read(&mut rx).await.as_subscribe_update().update_oneof
    else {
        panic!("latest filter owner ack");
    };
    assert_eq!(owner.accounts.len(), 1);
    assert_eq!(
        owner.accounts[0].pubkey,
        Pubkey::new_from_array([2; 32]).to_string()
    );
    b.send(
        CommitmentLevel::Confirmed,
        Arc::new(vec![Message::Slot(Arc::new(fixtures::message_slot(
            12,
            SlotStatus::CreatedBank,
        )))]),
    );
    assert!(
        matches!(read(&mut rx).await.message, FilteredUpdateOneof::Slot(_)),
        "no intermediate filter owner ack remains queued"
    );
    handle.abort();
}

#[tokio::test]
async fn same_slot_competing_bank_ids_are_not_overwritten_in_seals() {
    let b = SubscriberChannels::new(64, 64, 64);
    let mut c = spawn(b.clone());
    install(&mut c, &request(true)).await;
    for bank_id in [100, 101] {
        b.observe_callback(10);
        b.order_integrity.register_bank((10, bank_id));
        b.send_group(
            CommitmentLevel::Confirmed,
            Arc::new(vec![]),
            Some(GroupBoundary::Begin(BankGroup {
                slot: 10,
                bank_id,
                observed: 0,
                executed: 0,
                valid: true,
                resource_limit: false,
                source_after_seal: false,
            })),
        );
        let mut m = fixtures::message_block_meta(10);
        Arc::make_mut(&mut m).block_meta.bank_id = bank_id;
        b.send(
            CommitmentLevel::Confirmed,
            Arc::new(vec![Message::BlockMeta(m)]),
        );
        let mut slot = fixtures::message_slot(10, SlotStatus::Confirmed);
        slot.bank_id = Some(bank_id);
        b.send_group(
            CommitmentLevel::Confirmed,
            Arc::new(vec![Message::Slot(Arc::new(slot))]),
            Some(GroupBoundary::End { slot: 10, bank_id }),
        );
        for _ in 0..2 {
            read(&mut c.1).await;
        }
        let Some(UpdateOneof::OrderSlotSeal(seal)) =
            read(&mut c.1).await.as_subscribe_update().update_oneof
        else {
            panic!("separate Bank seal");
        };
        assert_eq!(seal.slot, Some(10));
        assert_eq!(seal.bank_id, Some(bank_id));
        assert_eq!(seal.event_count, Some(0));
    }
    // Two conflicting confirmed banks remain explicit evidence for the reader to reject;
    // source envelopes cannot silently collapse them into a slot-only entry.
    c.2.abort();
}

#[tokio::test]
async fn broadcast_lag_is_transport_failure_and_cannot_be_normal_b_end() {
    let b = SubscriberChannels::new(1, 1, 1);
    let mut c = spawn(b.clone());
    install(&mut c, &request(true)).await;
    for slot in 10..14 {
        b.send(
            CommitmentLevel::Confirmed,
            Arc::new(vec![Message::Slot(Arc::new(fixtures::message_slot(
                slot,
                SlotStatus::CreatedBank,
            )))]),
        );
    }
    let failure = tokio::time::timeout(Duration::from_secs(2), c.1.recv())
        .await
        .expect("lag is observable")
        .expect("transport status")
        .expect_err("old A lag policy reports transport error");
    assert!(failure.message().contains("lagged"));
    tokio::time::timeout(Duration::from_secs(2), c.2)
        .await
        .expect("client exits after real broadcast lag")
        .expect("client task returns normally");
}

#[tokio::test]
async fn invalid_source_bank_gaps_b_and_keeps_original_a_tail() {
    let b = SubscriberChannels::new(64, 64, 64);
    let mut c = spawn(b.clone());
    install(&mut c, &request(true)).await;
    b.observe_callback(10);
    b.order_integrity.register_bank((10, 10));
    b.send_group(
        CommitmentLevel::Confirmed,
        Arc::new(group_content(10, false)),
        Some(GroupBoundary::Begin(BankGroup {
            slot: 10,
            bank_id: 10,
            observed: 2,
            executed: 1,
            valid: false,
            resource_limit: false,
            source_after_seal: false,
        })),
    );
    meta(&b, 10);
    end(&b, 10);
    let mut gap = false;
    let mut old = 0;
    for _ in 0..6 {
        let update = read(&mut c.1).await;
        match update.as_subscribe_update().update_oneof {
            Some(UpdateOneof::OrderGap(g)) => {
                gap = true;
                assert_eq!(g.reason, Some(2));
            }
            Some(
                UpdateOneof::OrderSlotSeal(_)
                | UpdateOneof::OrderEpochSeal(_)
                | UpdateOneof::TransactionOrder(_),
            ) => panic!("invalid Bank cannot produce complete coverage"),
            _ => old += 1,
        }
    }
    assert!(gap);
    assert_eq!(old, 5);
    assert!(!c.2.is_finished());
    c.2.abort();
}

#[allow(dead_code)]
#[path = "../tests/fixtures/order_source/revision_baseline_reconstruction.rs"]
mod revision_baseline;
const REVISION_TIMESTAMP: Timestamp = Timestamp {
    seconds: 1700000000,
    nanos: 123,
};
fn revision_callbacks(slot: u64, bank_id: u64) -> Vec<Message> {
    let mut messages = Vec::new();
    for key in crate::block_reconstruction::block_machine::MUST_HAVE_SYSVAR_ACCOUNTS {
        let mut a = fixtures::simple_message_account(key, Pubkey::default());
        let m = Arc::make_mut(&mut a);
        m.slot = slot;
        m.bank_id = Some(bank_id);
        m.created_at = REVISION_TIMESTAMP;
        messages.push(Message::Account(a));
    }
    let mut created = fixtures::message_slot(slot, SlotStatus::CreatedBank);
    created.bank_id = Some(bank_id);
    created.created_at = REVISION_TIMESTAMP;
    messages.push(Message::Slot(Arc::new(created)));
    for mut m in group_content(slot, false) {
        match &mut m {
            Message::Account(a) => {
                let a = Arc::make_mut(a);
                a.bank_id = Some(bank_id);
                a.created_at = REVISION_TIMESTAMP;
            }
            Message::Transaction(t) => {
                let t = Arc::make_mut(t);
                t.bank_id = bank_id;
                t.created_at = REVISION_TIMESTAMP;
            }
            _ => {}
        }
        messages.push(m);
    }
    let mut entry = fixtures::message_entry(slot, 0);
    let e = Arc::make_mut(&mut entry);
    e.bank_id = bank_id;
    e.created_at = REVISION_TIMESTAMP;
    e.executed_transaction_count = 1;
    messages.push(Message::Entry(entry));
    let mut meta = fixtures::message_block_meta(slot);
    let m = Arc::make_mut(&mut meta);
    m.created_at = REVISION_TIMESTAMP;
    m.block_meta.bank_id = bank_id;
    m.block_meta.executed_transaction_count = 1;
    m.block_meta.entries_count = 1;
    messages.push(Message::BlockMeta(meta));
    for status in [
        SlotStatus::Processed,
        SlotStatus::Confirmed,
        SlotStatus::Finalized,
    ] {
        let mut m = fixtures::message_slot(slot, status);
        m.bank_id = Some(bank_id);
        m.created_at = REVISION_TIMESTAMP;
        messages.push(Message::Slot(Arc::new(m)));
    }
    messages
}
// LIVE_ORDER_REFERENCE_BEGIN
async fn revision_baseline_loop(
    mut rx: mpsc::UnboundedReceiver<crate::block_reconstruction::BlockReconstructionMessage>, // V18 ADAPT: path moved to crate::block_reconstruction
    broadcast: SubscriberChannels,
    relay_tx: mpsc::UnboundedSender<crate::geyser::RelayedItem>, // V18 ADAPT: v18 single processed owner relay
) {
    let mut machine = revision_baseline::BlockMachineStorage::new(16);
    while let Some(batch) = rx.recv().await {
        match batch {
            crate::block_reconstruction::BlockReconstructionMessage::SealGated(m) => machine.add(m), // V18 ADAPT: Single -> SealGated
            crate::block_reconstruction::BlockReconstructionMessage::BroadcastBatch(ms) => { // V18 ADAPT: Batch -> BroadcastBatch
                for m in ms.iter() {
                    machine.add(m.clone());
                }
            }
        }
        while let Some((u, frozen)) = machine.pop_ready_block() {
            let level = match u.commitment {
                solana_commitment_config::CommitmentLevel::Processed => CommitmentLevel::Processed,
                solana_commitment_config::CommitmentLevel::Confirmed => CommitmentLevel::Confirmed,
                solana_commitment_config::CommitmentLevel::Finalized => CommitmentLevel::Finalized,
            };
            if level != CommitmentLevel::Processed {
                broadcast.send(level, frozen.messages());
            }
            let mut messages = vec![Message::Block(frozen.get_message_block())];
            if let Some(footer) = frozen.get_block_footer() {
                messages.push(Message::BlockFooter(footer));
            }
            messages.push(Message::BlockMeta(frozen.get_block_meta()));
            if level == CommitmentLevel::Processed { // V18 ADAPT: Processed sends go through relay_tx
                let _ = relay_tx.send(crate::geyser::RelayedItem::Batch(Arc::new(messages))); // V18 ADAPT: single processed owner
            } else {
                broadcast.send(level, Arc::new(messages));
            }
            let status = match level {
                CommitmentLevel::Processed => SlotStatus::Processed,
                CommitmentLevel::Confirmed => SlotStatus::Confirmed,
                CommitmentLevel::Finalized => SlotStatus::Finalized,
            };
            let m = Arc::new(vec![Message::Slot(Arc::new(MessageSlot {
                slot: u.slot,
                parent: u.parent_slot,
                status,
                dead_error: None,
                bank_id: Some(u.bank_id),
                created_at: REVISION_TIMESTAMP,
            }))]);
            for level in [
                CommitmentLevel::Processed,
                CommitmentLevel::Confirmed,
                CommitmentLevel::Finalized,
            ] {
                if level == CommitmentLevel::Processed { // V18 ADAPT: Processed sends go through relay_tx
                    let _ = relay_tx.send(crate::geyser::RelayedItem::Batch(Arc::clone(&m))); // V18 ADAPT: single processed owner
                } else {
                    broadcast.send(level, Arc::clone(&m));
                }
            }
        }
    }
}
// LIVE_ORDER_REFERENCE_END
#[tokio::test]
async fn revision_r1_zero_b_callback_pipeline_matches_3a3d1cd_without_order_work() {
    async fn run(
        baseline: bool,
        shared_filter: Filter,
    ) -> (
        Vec<Vec<u8>>,
        Arc<crate::order_integrity::OrderIntegrity>,
        usize,
    ) {
        let mut b = SubscriberChannels::new(64, 64, 64);
        b.revision_timestamp = Some(REVISION_TIMESTAMP);
        let audit = Arc::clone(&b.order_integrity);
        let mut client = spawn(b.clone());
        client
            .0
            .send(Ok((None, shared_filter)))
            .expect("A filter");
        read(&mut client.1).await;
        let (tx, rx) = mpsc::unbounded_channel();
        let (reconstruct_tx, reconstruct_rx) = mpsc::unbounded_channel();
        let (_geyser_idx_tx, geyser_idx_rx) = mpsc::unbounded_channel();
        let (_recon_idx_tx, recon_idx_rx) = mpsc::unbounded_channel();
        let (relay_tx, relay_rx) = mpsc::unbounded_channel();
        let (bank_thread, bank_thread_handle) = BankThread::spawn().expect("bank thread");
        let ingress = tokio::spawn(GrpcService::geyser_loop(
            crate::stream::tokio::BatchStreamUnboundedReceiver::new(rx),
            b.clone(),
            geyser_idx_rx,
            relay_rx,
            reconstruct_tx,
        ));
        let reconstruct = if baseline {
            drop(bank_thread);
            tokio::spawn(revision_baseline_loop(reconstruct_rx, b.clone(), relay_tx))
        } else {
            tokio::spawn(GrpcService::block_reconstruction_loop(
                crate::stream::tokio::BatchStreamUnboundedReceiver::new(reconstruct_rx),
                b.clone(),
                recon_idx_rx,
                relay_tx,
                None,
                None,
                16,
                bank_thread,
            ))
        };
        for m in revision_callbacks(10, 10) {
            let live_lifecycle = baseline
                && matches!(
                    &m,
                    Message::Slot(s)
                        if matches!(
                            s.status,
                            SlotStatus::CreatedBank
                                | SlotStatus::FirstShredReceived
                                | SlotStatus::Completed
                                | SlotStatus::Dead
                        )
                );
            let live_msg = live_lifecycle.then(|| m.clone());
            tx.send(m).expect("callback queue");
            if let Some(lifecycle_msg) = live_msg {
                // LIVE ENTRY ROUTING (5d10ffe4e94c27088ddcf4738e87fe1fdf464a7e entry.rs:541-550/589-597)
                let messages = Arc::new(vec![lifecycle_msg]);
                b.send(CommitmentLevel::Confirmed, Arc::clone(&messages));
                b.send(CommitmentLevel::Finalized, messages);
            }
        }
        drop(tx);
        let mut result = Vec::new();
        loop {
            let u = read(&mut client.1).await;
            let done = matches!(&u.message,FilteredUpdateOneof::Slot(s)if s.slot==10 && s.status==SlotStatus::Finalized);
            result.push(u.encode_to_vec());
            if done {
                break;
            }
        }
        ingress.await.expect("ingress");
        reconstruct.abort();
        client.2.abort();
        bank_thread_handle.stop_and_join();
        let credit_owners = client.1.revision_credit_owners();
        (result, audit, credit_owners)
    }
    let f = filter(&request(false));
    let (reference, _, reference_credit_owners) = run(true, f.clone()).await;
    let (actual, audit, actual_credit_owners) = run(false, f).await;
    assert_eq!(
        (reference_credit_owners, actual_credit_owners),
        (0, 0),
        "zero B baseline/current queue must not clone per-message credit ownership"
    );
    assert_eq!(
        actual, reference,
        "callback queue to reconstruction to A wire must match frozen 3a3d1cd"
    );
    assert_eq!(
        audit.revision_locks.load(Ordering::Relaxed),
        0,
        "zero B: no integrity locks"
    );
    assert_eq!(
        audit.revision_bank_scans.load(Ordering::Relaxed),
        0,
        "zero B: no Bank validation scan"
    );
    assert_eq!(
        audit.revision_client_work.load(Ordering::Relaxed),
        0,
        "zero B: no B queue/timer/client scheduling"
    );
}

fn revision_request(
    keys: &[u8],
    previous: Option<&yellowstone_grpc_proto::prelude::OrderContext>,
) -> SubscribeRequest {
    let mut r = request(previous.is_some());
    r.accounts.get_mut("accounts").expect("accounts").account = keys
        .iter()
        .map(|k| Pubkey::new_from_array([*k; 32]).to_string())
        .collect();
    if let Some(context) = previous {
        let order = r.order_writes.as_mut().expect("B request");
        order.request_version = context.request_version.and_then(|v| v.checked_add(1));
        order.previous_epoch = Some(context.source_epoch.clone());
        order.tracked_keys = keys.iter().map(|k| vec![*k; 32]).collect();
        order.request_sha256 = request_digest(order);
    }
    r
}
fn revision_tracked_filter(r: &SubscribeRequest) -> Filter {
    // The real inbound stream retains subsequent A requests once B was requested.
    let mut f = filter(r);
    f.order_source = Some(Arc::new(r.clone()));
    f
}
#[tokio::test]
async fn revision_r2_pending_scope_removed_by_installed_a_filter_is_rejected() {
    for second_b in [false, true] {
        let b = SubscriberChannels::new(64, 64, 64);
        let mut c = spawn(b.clone());
        let initial = install(&mut c, &request(true)).await.expect("initial");
        begin(&b, 10, false);
        for _ in 0..4 {
            read(&mut c.1).await;
        }
        let replace = revision_request(&[1, 2], initial.context.as_ref());
        let pending_hash = replace
            .order_writes
            .as_ref()
            .expect("replace")
            .request_sha256
            .clone();
        c.0.send(Ok((None, revision_tracked_filter(&replace))))
            .expect("pending replace");
        assert!(matches!(
            read(&mut c.1).await.message,
            FilteredUpdateOneof::OwnerRejectExemption(_)
        ));
        let next = if second_b {
            revision_request(&[1, 3], initial.context.as_ref())
        } else {
            revision_request(&[1], None)
        };
        c.0.send(Ok((None, revision_tracked_filter(&next))))
            .expect("A removes pending K1");
        let mut seen = Vec::new();
        loop {
            let u = read(&mut c.1).await;
            let owner = matches!(u.message, FilteredUpdateOneof::OwnerRejectExemption(_));
            seen.push(u);
            if owner {
                break;
            }
        }
        meta(&b, 10);
        end(&b, 10);
        b.send(
            CommitmentLevel::Confirmed,
            Arc::new(vec![Message::Slot(Arc::new(fixtures::message_slot(
                20,
                SlotStatus::CreatedBank,
            )))]),
        );
        loop {
            let u = read(&mut c.1).await;
            let done = matches!(&u.message,FilteredUpdateOneof::Slot(s)if s.slot==20);
            seen.push(u);
            if done {
                break;
            }
        }
        assert!(!seen.iter().any(|u|matches!(u.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderCoverageAck(a))if a.context.as_ref().and_then(|c|c.request_version)==Some(2))),"pending K1 scope cannot activate after installed A removes its coverage");
        assert!(seen.iter().any(|u|matches!(u.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderRejected(r))if r.reason==Some(3) && r.request_sha256==Some(pending_hash.clone()))),"cancelled pending request needs its own explicit rejection");
        if second_b {
            let hash = next
                .order_writes
                .as_ref()
                .expect("second B")
                .request_sha256
                .clone();
            assert!(seen.iter().any(|u|matches!(u.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderRejected(r))if r.reason==Some(4) && r.request_sha256==Some(hash.clone()))),"second concurrent B remains PENDING_EXISTS");
        }
        let close = SubscribeRequest {
            order_close: Some(SubscribeRequestOrderClose {
                context: initial.context,
                tracked_keys_sha256: initial.tracked_keys_sha256,
            }),
            ..Default::default()
        };
        c.0.send(Ok((None, Filter::order_control(close))))
            .expect("old scope still usable");
        assert!(
            matches!(read(&mut c.1).await.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderEpochSeal(s))if s.reason==Some(2))
        );
        c.2.abort();
    }
}
#[tokio::test]
async fn revision_r2_pending_ack_binds_latest_installed_owner_registry() {
    let b = SubscriberChannels::new(64, 64, 64);
    let mut c = spawn(b.clone());
    let initial = install(&mut c, &request(true)).await.expect("initial");
    begin(&b, 10, false);
    for _ in 0..4 {
        read(&mut c.1).await;
    }
    let replace = revision_request(&[1, 2], initial.context.as_ref());
    c.0.send(Ok((None, revision_tracked_filter(&replace))))
        .expect("replace");
    read(&mut c.1).await;
    let a = revision_request(&[1, 2, 3], None);
    c.0.send(Ok((None, revision_tracked_filter(&a))))
        .expect("retained pending keys");
    let owner = read(&mut c.1).await;
    assert!(matches!(
        owner.message,
        FilteredUpdateOneof::OwnerRejectExemption(_)
    ));
    meta(&b, 10);
    end(&b, 10);
    for _ in 0..4 {
        read(&mut c.1).await;
    }
    let Some(UpdateOneof::OrderCoverageAck(ack)) =
        read(&mut c.1).await.as_subscribe_update().update_oneof
    else {
        panic!("new ack");
    };
    assert_eq!(
        ack.owner_exemption_update_sha256,
        crate::order_protocol::sha256(&owner.encode_to_vec()),
        "activation must attest the current installed owner registry"
    );
    c.2.abort();
}

async fn revision_sealed_history(
    q: &OrderQueue,
    rx: &mut LoadAwareReceiver<TonicResult<FilteredUpdate>>,
) -> (
    crate::order_stream::OrderSession,
    Arc<crate::order_integrity::OrderIntegrity>,
    Vec<yellowstone_grpc_proto::prelude::OrderContext>,
) {
    let registry = Arc::new(crate::order_integrity::OrderIntegrity::new(
        Default::default(),
    ));
    let mut order = crate::order_stream::OrderSession::default();
    order.register_watch(&registry).expect("watch");
    let mut client = ClientSession::new(
        0,
        Some("history".into()),
        "history".into(),
        CancellationToken::new(),
        None,
    );
    let acks = std::cell::RefCell::new(Vec::new());
    {
        let mut send = |u: FilteredUpdate| -> anyhow::Result<()> {
            if let Some(UpdateOneof::OrderCoverageAck(ack)) = u.as_subscribe_update().update_oneof {
                acks.borrow_mut().push(ack);
            }
            q.send(u)
        };
        for (slot, keys) in [(10, vec![1]), (20, vec![1, 2])] {
            let r = if slot == 10 {
                request(true)
            } else {
                revision_request(
                    &keys,
                    acks.borrow().last().and_then(
                        |a: &yellowstone_grpc_proto::prelude::SubscribeUpdateOrderCoverageAck| {
                            a.context.as_ref()
                        },
                    ),
                )
            };
            let owner = client
                .install_filter(revision_tracked_filter(&r))
                .expect("install")
                .expect("actual owner ack");
            order
                .request(&r, &owner, slot - 10, &mut send)
                .expect("scope");
            registry.register_bank((slot, slot));
            order
                .begin(
                    BankGroup {
                        slot,
                        bank_id: slot,
                        observed: 0,
                        executed: 0,
                        valid: true,
                        resource_limit: false,
                        source_after_seal: false,
                    },
                    &mut send,
                )
                .expect("group");
            let mut meta = fixtures::message_block_meta(slot);
            Arc::make_mut(&mut meta).block_meta.bank_id = slot;
            let m = Message::BlockMeta(meta);
            let updates = client
                .filter
                .get_updates(&m, Some(CommitmentLevel::Confirmed));
            order
                .observe_sent(&m, &updates, &mut send)
                .expect("metadata");
            let m = Message::Slot(Arc::new(fixtures::message_slot(
                slot,
                SlotStatus::Confirmed,
            )));
            let updates = client
                .filter
                .get_updates(&m, Some(CommitmentLevel::Confirmed));
            order
                .observe_sent(&m, &updates, &mut send)
                .expect("Confirmed");
            order.end(slot, slot, slot, &mut send).expect("slot seal");
        }
        let ack = acks.borrow().last().expect("last ack").clone();
        order
            .close(
                &SubscribeRequest {
                    order_close: Some(SubscribeRequestOrderClose {
                        context: ack.context,
                        tracked_keys_sha256: ack.tracked_keys_sha256,
                    }),
                    ..Default::default()
                },
                &mut send,
            )
            .expect("close second historical epoch");
    }
    let mut seals = 0;
    for _ in 0..6 {
        if matches!(
            read(rx).await.as_subscribe_update().update_oneof,
            Some(UpdateOneof::OrderEpochSeal(_))
        ) {
            seals += 1;
        }
    }
    assert_eq!(seals, 2, "two epochs were actually sealed on the queue");
    let contexts = acks
        .into_inner()
        .into_iter()
        .map(|a| a.context.expect("context"))
        .collect();
    (order, registry, contexts)
}
fn revision_fill_control(q: &OrderQueue) -> usize {
    let control = q.control.as_ref().expect("control lane");
    let mut count = 0;
    loop {
        let remaining = 4096 - control.current_weight();
        let mut selected = None;
        for len in (1..=1024).rev() {
            let update = crate::order_protocol::control(UpdateOneof::OrderRejected(
                yellowstone_grpc_proto::prelude::SubscribeUpdateOrderRejected {
                    source_stream_id: vec![1; 16],
                    reason: Some(1),
                    detail: "x".repeat(len),
                    ..Default::default()
                },
            ));
            if update.encoded_len() <= remaining {
                selected = Some(update);
                break;
            }
        }
        let Some(update) = selected else {
            break;
        };
        q.send(update).expect("fill exact control credit");
        count += 1;
    }
    assert!(
        4096 - control.current_weight() < 80,
        "even a small historical gap cannot fit"
    );
    count
}
#[tokio::test]
async fn revision_r3_all_sealed_epochs_are_revoked_after_control_credit_returns() {
    let (a, mut rx) = load_aware_channel(1, WeightScales::default());
    let q = OrderQueue::new(
        &a,
        &crate::plugin::filter::limits::FilterLimitsOrder {
            control_bytes: 4096,
            ..Default::default()
        },
    );
    let (mut order, registry, contexts) = revision_sealed_history(&q, &mut rx).await;
    let filled = revision_fill_control(&q);
    registry.note_late((10, 10));
    registry.note_late((20, 20));
    order
        .late((10, 10), &mut |u| q.send(u))
        .expect("retain E1 revocation");
    order
        .late((20, 20), &mut |u| q.send(u))
        .expect("retain E2 revocation");
    a.try_send(Ok(FilteredUpdate::new_empty(FilteredUpdateOneof::ping())))
        .expect("A original capacity remains available");
    for _ in 0..filled {
        read(&mut rx).await;
    }
    q.flush();
    let mut epochs = std::collections::HashSet::new();
    let mut a_seen = false;
    while let Ok(Some(update)) = tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
        let update = update.expect("healthy stream");
        match update.as_subscribe_update().update_oneof {
            Some(UpdateOneof::OrderGap(g)) => {
                assert_eq!(g.reason, Some(7));
                epochs.insert(g.context.expect("affected context").source_epoch);
            }
            Some(UpdateOneof::Ping(_)) => a_seen = true,
            _ => panic!("unexpected normal seal/update during revocation"),
        }
    }
    assert!(a_seen);
    assert_eq!(
        epochs,
        contexts.into_iter().map(|c| c.source_epoch).collect(),
        "every sealed epoch needs its own explicit revocation; one gap cannot mask another"
    );
}
#[tokio::test]
async fn revision_r3_reported_changes_only_after_gap_is_queued_or_retained() {
    let (a, mut rx) = load_aware_channel(1, WeightScales::default());
    let q = OrderQueue::new(&a, &Default::default());
    let (mut order, registry, contexts) = revision_sealed_history(&q, &mut rx).await;
    registry.note_late((10, 10));
    assert!(order
        .late((10, 10), &mut |_| anyhow::bail!(
            "injected enqueue/retention failure"
        ))
        .is_err());
    order
        .check_deadline(&mut |u| q.send(u))
        .expect("sticky retry");
    let update = tokio::time::timeout(Duration::from_millis(50), rx.recv())
        .await
        .expect("failed enqueue must not consume the source notice")
        .expect("gap")
        .expect("stream");
    assert!(
        matches!(update.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderGap(g))if g.context.as_ref()==Some(&contexts[0]))
    );
}

#[tokio::test]
async fn revision_r5_real_reconstruction_exposes_conflicting_confirmed_and_preserves_a() {
    let mut b = SubscriberChannels::new(128, 128, 128);
    b.revision_timestamp = Some(REVISION_TIMESTAMP);
    let mut on = spawn(b.clone());
    let mut off = spawn(b.clone());
    let initial = install(&mut on, &request(true)).await.expect("B ack");
    install(&mut off, &request(false)).await;
    let mut processed_rx = b.subscribe(CommitmentLevel::Processed);
    let (tx, rx) = mpsc::unbounded_channel();
    let (source_tx, source_rx) = mpsc::unbounded_channel();
    let (_geyser_idx_tx, geyser_idx_rx) = mpsc::unbounded_channel();
    let (_recon_idx_tx, recon_idx_rx) = mpsc::unbounded_channel();
    let (relay_tx, relay_rx) = mpsc::unbounded_channel();
    let (bank_thread, bank_thread_handle) = BankThread::spawn().expect("bank thread");
    let ingress = tokio::spawn(GrpcService::geyser_loop(
        crate::stream::tokio::BatchStreamUnboundedReceiver::new(rx),
        b.clone(),
        geyser_idx_rx,
        relay_rx,
        source_tx,
    ));
    let source = tokio::spawn(GrpcService::block_reconstruction_loop(
        crate::stream::tokio::BatchStreamUnboundedReceiver::new(source_rx),
        b.clone(),
        recon_idx_rx,
        relay_tx,
        None,
        None,
        16,
        bank_thread,
    ));
    let send = |m: Message| {
        b.observe_callback(m.get_slot());
        tx.send(m).expect("callback queue");
    };
    for bank in [200, 201] {
        for m in revision_callbacks(20, bank) {
            if !matches!(&m,Message::Slot(s)if matches!(s.status,SlotStatus::Confirmed|SlotStatus::Finalized))
            {
                send(m);
            }
        }
    }
    let mut a_on = Vec::new();
    let mut processed = std::collections::HashSet::new();
    while processed.len() < 2 {
        let env = tokio::time::timeout(Duration::from_secs(2), processed_rx.recv())
            .await
            .expect("processed timeout")
            .expect("processed channel open");
        for m in env.iter() {
            if let Message::Slot(s) = m {
                if s.slot == 20 && s.status == SlotStatus::Processed {
                    processed.insert(s.bank_id.expect("bank"));
                }
            }
        }
    }
    assert_eq!(
        processed,
        std::collections::HashSet::from([200, 201]),
        "both banks were frozen by the real source"
    );
    let confirmation = |bank| {
        let mut s = fixtures::message_slot(20, SlotStatus::Confirmed);
        s.bank_id = Some(bank);
        s.created_at = REVISION_TIMESTAMP;
        Message::Slot(Arc::new(s))
    };
    send(confirmation(200));
    loop {
        let u = read(&mut on.1).await;
        let sealed = matches!(u.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderSlotSeal(s))if s.bank_id==Some(200));
        if !matches!(u.message, FilteredUpdateOneof::Order(_)) {
            a_on.push(u.encode_to_vec());
        }
        if sealed {
            break;
        }
    }
    // Only a conflicting status follows; there is no late account/tx/meta/footer.
    send(confirmation(201));
    for m in revision_callbacks(22, 22) {
        if !matches!(&m,Message::Slot(s)if s.status==SlotStatus::Finalized) {
            send(m);
        }
    }
    let mut gap = false;
    loop {
        let u = read(&mut on.1).await;
        if let Some(UpdateOneof::OrderGap(g)) = u.as_subscribe_update().update_oneof {
            gap = g.reason == Some(7) && g.context == initial.context;
        }
        let done = matches!(&u.message,FilteredUpdateOneof::Slot(s)if s.slot==22 && s.status==SlotStatus::Confirmed);
        if !matches!(u.message, FilteredUpdateOneof::Order(_)) {
            a_on.push(u.encode_to_vec());
        }
        if done {
            break;
        }
    }
    let mut a_off = Vec::new();
    loop {
        let u = read(&mut off.1).await;
        let done = matches!(&u.message,FilteredUpdateOneof::Slot(s)if s.slot==22 && s.status==SlotStatus::Confirmed);
        a_off.push(u.encode_to_vec());
        if done {
            break;
        }
    }
    assert_eq!(
        a_on, a_off,
        "legacy projection retains the old conflict/drop behavior and original raw order"
    );
    let close = SubscribeRequest {
        order_close: Some(SubscribeRequestOrderClose {
            context: initial.context,
            tracked_keys_sha256: initial.tracked_keys_sha256,
        }),
        ..Default::default()
    };
    on.0.send(Ok((None, Filter::order_control(close))))
        .expect("close after conflict");
    let response = read(&mut on.1).await;
    assert!(
        gap,
        "the real discarded/conflicting Confirmed branch must revoke B, not disappear"
    );
    assert!(
        !matches!(response.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderEpochSeal(s))if s.reason==Some(2)),
        "conflict cannot be followed by NORMAL_END"
    );
    assert!(!on.2.is_finished());
    assert!(!off.2.is_finished());
    drop(tx);
    ingress.await.expect("ingress");
    source.abort();
    on.2.abort();
    off.2.abort();
    bank_thread_handle.stop_and_join();
}

// Exercise the real callback queue, reconstruction and client, before either Bank freezes.
async fn revision2_prefreeze_conflict_case(replace: bool, repeat_confirmed: bool) {
    let mut b = SubscriberChannels::new(128, 128, 128);
    b.revision_timestamp = Some(REVISION_TIMESTAMP);
    let mut on = spawn(b.clone());
    let mut off = spawn(b.clone());
    let initial = install(&mut on, &request(true)).await.expect("B ack");
    install(&mut off, &request(false)).await;
    let (tx, rx) = mpsc::unbounded_channel();
    let (source_tx, source_rx) = mpsc::unbounded_channel();
    let (_geyser_idx_tx, geyser_idx_rx) = mpsc::unbounded_channel();
    let (_recon_idx_tx, recon_idx_rx) = mpsc::unbounded_channel();
    let (relay_tx, relay_rx) = mpsc::unbounded_channel();
    let (bank_thread, bank_thread_handle) = BankThread::spawn().expect("bank thread");
    let ingress = tokio::spawn(GrpcService::geyser_loop(
        crate::stream::tokio::BatchStreamUnboundedReceiver::new(rx),
        b.clone(),
        geyser_idx_rx,
        relay_rx,
        source_tx,
    ));
    let source = tokio::spawn(GrpcService::block_reconstruction_loop(
        crate::stream::tokio::BatchStreamUnboundedReceiver::new(source_rx),
        b.clone(),
        recon_idx_rx,
        relay_tx,
        None,
        None,
        16,
        bank_thread,
    ));
    let send = |m: Message| {
        b.observe_callback(m.get_slot());
        tx.send(m).expect("callback queue");
    };
    let status = |bank, status| {
        let mut s = fixtures::message_slot(20, status);
        s.bank_id = Some(bank);
        s.created_at = REVISION_TIMESTAMP;
        Message::Slot(Arc::new(s))
    };
    send(status(200, SlotStatus::CreatedBank));
    send(status(201, SlotStatus::CreatedBank));
    send(status(200, SlotStatus::Confirmed));
    send(status(201, SlotStatus::Confirmed));
    // Only now supply the input that can freeze the winning Bank.
    for m in revision_callbacks(20, 200) {
        if !matches!(&m, Message::Slot(s) if matches!(s.status,
            SlotStatus::CreatedBank | SlotStatus::Confirmed | SlotStatus::Finalized))
        {
            send(m);
        }
    }
    send(status(
        200,
        if repeat_confirmed {
            SlotStatus::Confirmed
        } else {
            SlotStatus::Finalized
        },
    ));
    // A later complete Bank supplies a deterministic processing barrier.
    for m in revision_callbacks(22, 220) {
        send(m);
    }
    let mut a_on = Vec::new();
    let mut gap = false;
    loop {
        let u = read(&mut on.1).await;
        if matches!(
            u.as_subscribe_update().update_oneof,
            Some(UpdateOneof::OrderGap(_))
        ) {
            gap = true;
        }
        assert!(
            !matches!(
                u.as_subscribe_update().update_oneof,
                Some(UpdateOneof::OrderEpochSeal(_))
            ),
            "no normal epoch seal after prefreeze conflict"
        );
        let done = matches!(&u.message, FilteredUpdateOneof::Slot(s) if s.slot == 22 && s.status == SlotStatus::Finalized);
        if !matches!(u.message, FilteredUpdateOneof::Order(_)) {
            a_on.push(u.encode_to_vec());
        }
        if done {
            break;
        }
    }
    let mut a_off = Vec::new();
    loop {
        let u = read(&mut off.1).await;
        let done = matches!(&u.message, FilteredUpdateOneof::Slot(s) if s.slot == 22 && s.status == SlotStatus::Finalized);
        a_off.push(u.encode_to_vec());
        if done {
            break;
        }
    }
    assert_eq!(
        a_on, a_off,
        "prefreeze conflict must preserve A raw projection byte for byte"
    );
    if replace {
        on.0.send(Ok((
            None,
            revision_tracked_filter(&revision_request(&[1, 2], initial.context.as_ref())),
        )))
        .expect("replace exit");
    } else {
        let close = SubscribeRequest {
            order_close: Some(SubscribeRequestOrderClose {
                context: initial.context,
                tracked_keys_sha256: initial.tracked_keys_sha256,
            }),
            ..Default::default()
        };
        on.0.send(Ok((None, Filter::order_control(close))))
            .expect("close exit");
    }
    while let Ok(Some(u)) = tokio::time::timeout(Duration::from_millis(100), on.1.recv()).await {
        let u = u.expect("A transport healthy");
        if matches!(
            u.as_subscribe_update().update_oneof,
            Some(UpdateOneof::OrderGap(_))
        ) {
            gap = true;
        }
        assert!(
            !matches!(
                u.as_subscribe_update().update_oneof,
                Some(UpdateOneof::OrderEpochSeal(_))
            ),
            "close/replace must never seal an epoch after a prefreeze authoritative conflict"
        );
    }
    assert!(
        gap,
        "prefreeze authoritative conflict must remain sticky after winner/pending cleanup"
    );
    assert!(!on.2.is_finished());
    assert!(!off.2.is_finished());
    drop(tx);
    ingress.await.expect("ingress");
    source.abort();
    on.2.abort();
    off.2.abort();
    bank_thread_handle.stop_and_join();
}
#[tokio::test]
async fn revision2_n1_prefreeze_finalized_close() {
    revision2_prefreeze_conflict_case(false, false).await;
}
#[tokio::test]
async fn revision2_n1_prefreeze_finalized_replace() {
    revision2_prefreeze_conflict_case(true, false).await;
}
#[tokio::test]
async fn revision2_n1_prefreeze_reconfirmed_close() {
    revision2_prefreeze_conflict_case(false, true).await;
}
#[tokio::test]
async fn revision2_n1_prefreeze_reconfirmed_replace() {
    revision2_prefreeze_conflict_case(true, true).await;
}

mod tracked_account_history_v1 {
    use super::*;
    use crate::history_protocol as hp;
    use yellowstone_grpc_proto::prelude::{
        SubscribeRequestTrackedHistory, SubscribeRequestTrackedHistoryClose,
        SubscribeUpdateOrderCoverageAck, TransactionError,
    };
    fn paired(mut raw: SubscribeRequest) -> SubscribeRequest {
        let order = raw.order_writes.as_ref().expect("order request");
        let mut history = SubscribeRequestTrackedHistory {
            protocol_version: order.protocol_version,
            request_version: order.request_version,
            previous_epoch: order.previous_epoch.clone(),
            tracked_keys: order.tracked_keys.clone(),
            order_request_sha256: order.request_sha256.clone(),
            ..Default::default()
        };
        history.request_sha256 = hp::request_digest(&history);
        raw.tracked_account_history = Some(history);
        raw
    }
    async fn ready(c: &mut Client, r: &SubscribeRequest) -> SubscribeUpdateOrderCoverageAck {
        let order = install(c, r).await.expect("paired order ack");
        let history = read(&mut c.1).await;
        let Some(UpdateOneof::TrackedHistoryAck(history)) =
            history.as_subscribe_update().update_oneof
        else {
            panic!("history ack after order");
        };
        assert_eq!(history.context, order.context);
        assert_eq!(history.keys, order.keys);
        assert_eq!(history.switch_slot, Some(100));
        order
    }
    fn ingress_accounts(b: &SubscriberChannels, slot: u64) -> Vec<Message> {
        let normal = group_content(slot, false);
        let Message::Account(last) = &normal[0] else {
            panic!("account fixture");
        };
        let mut first = last.as_ref().clone();
        first.account.write_version = 6;
        first.account.txn_signature = Some(solana_signature::Signature::from([9; 64]));
        first.account.data = bytes::Bytes::from_static(&[1, 2, 3]);
        for account in [Arc::new(first), Arc::clone(last)] {
            b.observe_callback(slot);
            let mut guard = b.history.enter(
                slot,
                Some(slot),
                Some(account.account.pubkey.to_bytes()),
                false,
                false,
                true,
            );
            guard.attach(&account);
            drop(guard);
            b.history.retain(&account);
        }
        b.history.fence((slot, slot));
        normal
    }
    fn publish(b: &SubscriberChannels, slot: u64, content: Vec<Message>, count: u64) {
        b.send_group(
            CommitmentLevel::Confirmed,
            Arc::new(content),
            Some(GroupBoundary::Begin(BankGroup {
                slot,
                bank_id: slot,
                observed: count,
                executed: count,
                valid: true,
                resource_limit: false,
                source_after_seal: false,
            })),
        );
        let mut m = fixtures::message_block_meta(slot);
        Arc::make_mut(&mut m).block_meta.bank_id = slot;
        Arc::make_mut(&mut m).block_meta.executed_transaction_count = count;
        b.send(
            CommitmentLevel::Confirmed,
            Arc::new(vec![Message::BlockMeta(m)]),
        );
        end(b, slot);
    }
    async fn through_bank(c: &mut Client) -> Vec<FilteredUpdate> {
        let mut out = Vec::new();
        loop {
            let u = read(&mut c.1).await;
            let done = matches!(
                u.as_subscribe_update().update_oneof,
                Some(UpdateOneof::TrackedAccountBankSeal(_))
            );
            out.push(u);
            if done {
                return out;
            }
        }
    }
    #[tokio::test]
    async fn concurrent_ingress_session_defers_b_seals_and_keeps_a_bytes_equal() {
        let b = SubscriberChannels::new(64, 64, 64);
        let a = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        a.observe_callback(99);
        let mut on = spawn(b.clone());
        let mut off = spawn(a.clone());
        ready(&mut on, &paired(request(true))).await;
        install(&mut off, &request(false)).await;
        let content = group_content(100, false);
        let Message::Account(account) = &content[0] else {
            panic!("account fixture");
        };
        let mut guard = b.history.enter(
            100,
            Some(100),
            Some(account.account.pubkey.to_bytes()),
            false,
            false,
            true,
        );
        guard.attach(account);
        b.history.retain(account);
        b.history.fence((100, 100));
        publish(&b, 100, content.clone(), 1);
        publish(&a, 100, content, 1);
        let mut a_on = Vec::new();
        // A emits account, transaction, Confirmed and BlockMeta even with B's
        // ingress guard held. Neither order nor history may certify this Bank yet.
        for _ in 0..4 {
            let update = read(&mut on.1).await;
            assert!(
                !matches!(update.message, FilteredUpdateOneof::Order(_)),
                "B must wait for the callback tail"
            );
            a_on.push(update.encode_to_vec());
        }
        let mut a_off = Vec::new();
        for _ in 0..4 {
            a_off.push(read(&mut off.1).await.encode_to_vec());
        }
        assert_eq!(a_on, a_off);
        drop(guard);
        let emitted = through_bank(&mut on).await;
        let seals = emitted
            .iter()
            .filter_map(|u| match u.as_subscribe_update().update_oneof {
                Some(UpdateOneof::TrackedAccountBankSeal(s)) => Some(s),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(seals.len(), 1);
        assert_eq!(seals[0].observed_callback_count, Some(1));
        assert_eq!(seals[0].complete_bank, Some(true));
        on.2.abort();
        off.2.abort();
    }
    #[tokio::test]
    async fn all_versions_failed_and_null_writer_preserved_and_a_bytes_equal() {
        let b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        let a = SubscriberChannels::new(64, 64, 64);
        a.observe_callback(99);
        let mut on = spawn(b.clone());
        let mut off = spawn(a.clone());
        ready(&mut on, &paired(request(true))).await;
        install(&mut off, &request(false)).await;
        let mut content = ingress_accounts(&b, 100);
        if let Message::Transaction(tx) = &mut content[1] {
            Arc::make_mut(tx).transaction.meta.err = Some(TransactionError { err: vec![7] });
        }
        publish(&b, 100, content.clone(), 1);
        publish(&a, 100, content, 1);
        let emitted = through_bank(&mut on).await;
        let old = emitted
            .iter()
            .filter(|u| !matches!(u.message, FilteredUpdateOneof::Order(_)))
            .map(|u| u.encode_to_vec())
            .collect::<Vec<_>>();
        let mut reference = Vec::new();
        for _ in 0..old.len() {
            reference.push(read(&mut off.1).await.encode_to_vec());
        }
        assert_eq!(old, reference);
        let versions = emitted
            .iter()
            .filter_map(|u| match u.as_subscribe_update().update_oneof {
                Some(UpdateOneof::TrackedAccountVersion(v)) => Some(v),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].history_seq, Some(0));
        assert_eq!(versions[1].bank_seq, Some(1));
        assert_eq!(
            versions[0]
                .account
                .as_ref()
                .expect("first version")
                .account
                .as_ref()
                .expect("first account")
                .txn_signature,
            Some(vec![9; 64])
        );
        assert_eq!(
            versions[1]
                .account
                .as_ref()
                .expect("null version")
                .account
                .as_ref()
                .expect("null account")
                .txn_signature,
            None
        );
        assert!(emitted.iter().any(|u|matches!(u.as_subscribe_update().update_oneof,Some(UpdateOneof::TransactionOrder(o)) if o.err.is_some())));
        let Some(UpdateOneof::TrackedAccountBankSeal(seal)) = emitted
            .last()
            .expect("history seal")
            .as_subscribe_update()
            .update_oneof
        else {
            panic!("history seal");
        };
        assert_eq!(
            (
                seal.event_count,
                seal.observed_callback_count,
                seal.null_writer_count,
                seal.signed_writer_count
            ),
            (Some(2), Some(2), Some(1), Some(1))
        );
        on.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("close on");
        off.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("close off");
        on.2.await.expect("on task");
        off.2.await.expect("off task");
    }
    #[tokio::test]
    async fn zero_write_paired_close_and_late_after_normal_end_revoke() {
        let b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        let mut c = spawn(b.clone());
        let ack = ready(&mut c, &paired(request(true))).await;
        drop(b.history.enter(100, Some(100), None, false, false, false));
        b.history.fence((100, 100));
        b.observe_callback(100);
        publish(&b, 100, Vec::new(), 0);
        let outputs = through_bank(&mut c).await;
        let Some(UpdateOneof::TrackedAccountBankSeal(seal)) = outputs
            .last()
            .expect("zero seal")
            .as_subscribe_update()
            .update_oneof
        else {
            panic!("zero history seal");
        };
        assert_eq!(seal.event_count, Some(0));
        assert!(seal.first_history_seq.is_none() && seal.last_history_seq.is_none());
        assert_eq!(
            seal.ordered_events_sha256,
            crate::order_protocol::sha256(&[])
        );
        let close = SubscribeRequest {
            order_close: Some(SubscribeRequestOrderClose {
                context: ack.context.clone(),
                tracked_keys_sha256: ack.tracked_keys_sha256.clone(),
            }),
            tracked_history_close: Some(SubscribeRequestTrackedHistoryClose {
                context: ack.context.clone(),
                tracked_keys_sha256: ack.tracked_keys_sha256.clone(),
            }),
            ..Default::default()
        };
        c.0.send(Ok((None, Filter::order_control(close))))
            .expect("paired close");
        let order = read(&mut c.1).await;
        let history = read(&mut c.1).await;
        assert!(
            matches!(order.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderEpochSeal(e)) if e.reason==Some(2))
        );
        assert!(
            matches!(history.as_subscribe_update().update_oneof,Some(UpdateOneof::TrackedHistoryEpochSeal(e)) if e.reason==Some(2)&&e.end_slot_exclusive==Some(101)&&e.order_epoch_seal_sha256==crate::order_protocol::sha256(&order.encode_to_vec()))
        );
        drop(
            b.history
                .enter(100, Some(100), Some([1; 32]), false, false, true),
        );
        assert!(matches!(
            read(&mut c.1).await.as_subscribe_update().update_oneof,
            Some(UpdateOneof::OrderGap(_))
        ));
        assert!(matches!(
            read(&mut c.1).await.as_subscribe_update().update_oneof,
            Some(UpdateOneof::TrackedHistoryGap(gap)) if gap.slot==Some(100)&&gap.bank_id==Some(100)
        ));
        c.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("disconnect");
        c.2.await.expect("client task");
    }
    #[tokio::test]
    async fn half_register_half_close_and_reconnect_identity_are_rejected_or_renewed() {
        let b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        let mut c = spawn(b.clone());
        let ack = ready(&mut c, &paired(request(true))).await;
        let half = SubscribeRequest {
            order_close: Some(SubscribeRequestOrderClose {
                context: ack.context.clone(),
                tracked_keys_sha256: ack.tracked_keys_sha256.clone(),
            }),
            ..Default::default()
        };
        c.0.send(Ok((None, Filter::order_control(half))))
            .expect("half close");
        assert!(matches!(
            read(&mut c.1).await.as_subscribe_update().update_oneof,
            Some(UpdateOneof::TrackedHistoryRejected(_))
        ));
        let mut second = spawn(b.clone());
        let ack2 = ready(&mut second, &paired(request(true))).await;
        assert_ne!(
            ack.context
                .as_ref()
                .expect("first context")
                .source_stream_id,
            ack2.context
                .as_ref()
                .expect("second context")
                .source_stream_id
        );
        assert_ne!(
            ack.context.as_ref().expect("first context").source_epoch,
            ack2.context.as_ref().expect("second context").source_epoch
        );
        c.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("close first");
        second.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("close second");
        c.2.await.expect("first task");
        second.2.await.expect("second task");
        let mut half = paired(request(true));
        half.order_writes = None;
        assert!(hp::validate_pair(&half).is_err());
    }
    #[tokio::test]
    async fn paired_replace_waits_fixed_old_set_and_buffers_new_side() {
        let b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        let mut c = spawn(b.clone());
        let old = ready(&mut c, &paired(request(true))).await;
        let old_content = ingress_accounts(&b, 100); // retained but not yet broadcast: old-side obligation
        let mut replacement = request(true);
        let order = replacement.order_writes.as_mut().expect("order");
        order.request_version = Some(2);
        order.previous_epoch = old.context.as_ref().map(|c| c.source_epoch.clone());
        order.tracked_keys.push(vec![2; 32]);
        order.request_sha256 = request_digest(order);
        replacement
            .accounts
            .get_mut("accounts")
            .expect("accounts")
            .account
            .push(Pubkey::new_from_array([2; 32]).to_string());
        replacement = paired(replacement);
        c.0.send(Ok((None, filter(&replacement))))
            .expect("replace");
        assert!(matches!(
            read(&mut c.1).await.message,
            FilteredUpdateOneof::OwnerRejectExemption(_)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(30), c.1.recv())
                .await
                .is_err(),
            "no early ack or old seals"
        );
        c.0.send(Ok((None, filter(&replacement))))
            .expect("second pending control");
        assert!(matches!(
            read(&mut c.1).await.message,
            FilteredUpdateOneof::OwnerRejectExemption(_)
        ));
        assert!(
            matches!(read(&mut c.1).await.as_subscribe_update().update_oneof,Some(UpdateOneof::TrackedHistoryRejected(r)) if r.reason==Some(4))
        );
        let new_content = ingress_accounts(&b, 101);
        publish(&b, 101, new_content, 1);
        // A keeps moving while old-side B is pending.
        for _ in 0..5 {
            assert!(!matches!(
                read(&mut c.1).await.message,
                FilteredUpdateOneof::Order(_)
            ));
        }
        publish(&b, 100, old_content, 1);
        let old_out = through_bank(&mut c).await;
        assert!(old_out.iter().any(|u|matches!(u.as_subscribe_update().update_oneof,Some(UpdateOneof::TrackedAccountVersion(v)) if v.context==old.context)));
        let oe = read(&mut c.1).await;
        let he = read(&mut c.1).await;
        let oa = read(&mut c.1).await;
        let ha = read(&mut c.1).await;
        assert!(
            matches!(oe.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderEpochSeal(e)) if e.reason==Some(1))
        );
        assert!(
            matches!(he.as_subscribe_update().update_oneof,Some(UpdateOneof::TrackedHistoryEpochSeal(e)) if e.reason==Some(1)&&e.end_slot_exclusive==Some(101))
        );
        assert!(
            matches!(oa.as_subscribe_update().update_oneof,Some(UpdateOneof::OrderCoverageAck(a)) if a.active_from_slot==Some(101)&&a.keys[0].active_from_slot==Some(100))
        );
        assert!(
            matches!(ha.as_subscribe_update().update_oneof,Some(UpdateOneof::TrackedHistoryAck(a)) if a.switch_slot==Some(101))
        );
        through_bank(&mut c).await;
        c.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("disconnect");
        c.2.await.expect("client task");
    }
    #[tokio::test]
    async fn paired_replace_unblocks_after_abandoned_fork_is_rooted() {
        let b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        let mut c = spawn(b.clone());
        let old = ready(&mut c, &paired(request(true))).await;
        let slot100 = ingress_accounts(&b, 100);
        publish(&b, 100, slot100, 1);
        let out100 = through_bank(&mut c).await;
        assert!(
            !out100.iter().any(|u| matches!(
                u.as_subscribe_update().update_oneof,
                Some(UpdateOneof::OrderGap(_) | UpdateOneof::TrackedHistoryGap(_))
            )),
            "no gap on canonical bank 100"
        );
        // Abandoned fork bank (101, 9001): reaches account ingress / processed only, never confirmed.
        let mut fork_account = fixtures::simple_message_account(
            Pubkey::new_from_array([1; 32]),
            Pubkey::default(),
        );
        {
            let raw = Arc::make_mut(&mut fork_account);
            raw.slot = 101;
            raw.bank_id = Some(9001);
            raw.account.write_version = 10;
        }
        b.observe_callback(101);
        let mut guard = b.history.enter(
            101,
            Some(9001),
            Some(fork_account.account.pubkey.to_bytes()),
            false,
            false,
            true,
        );
        guard.attach(&fork_account);
        drop(guard);
        b.history.retain(&fork_account);
        let mut replacement = request(true);
        let order = replacement.order_writes.as_mut().expect("order");
        order.request_version = Some(2);
        order.previous_epoch = old.context.as_ref().map(|c| c.source_epoch.clone());
        order.tracked_keys.push(vec![2; 32]);
        order.request_sha256 = request_digest(order);
        replacement
            .accounts
            .get_mut("accounts")
            .expect("accounts")
            .account
            .push(Pubkey::new_from_array([2; 32]).to_string());
        replacement = paired(replacement);
        c.0.send(Ok((None, filter(&replacement))))
            .expect("replace");
        assert!(matches!(
            read(&mut c.1).await.message,
            FilteredUpdateOneof::OwnerRejectExemption(_)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), c.1.recv())
                .await
                .is_err(),
            "replace must not ack or seal while fork bank 101 is unresolved"
        );
        let new_content = ingress_accounts(&b, 102);
        publish(&b, 102, new_content, 1);
        for _ in 0..5 {
            assert!(
                !matches!(read(&mut c.1).await.message, FilteredUpdateOneof::Order(_)),
                "no B seal, ack, or gap before Rooted"
            );
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), c.1.recv())
                .await
                .is_err(),
            "still no ack or seal before Rooted"
        );
        b.history.rooted(100, Some(99), 100);
        b.history.rooted(102, Some(100), 102);
        let oe = tokio::time::timeout(Duration::from_secs(3), c.1.recv())
            .await
            .expect("replace must unblock after Rooted")
            .expect("stream open")
            .expect("order epoch seal");
        let he = read(&mut c.1).await;
        let oa = read(&mut c.1).await;
        let ha = read(&mut c.1).await;
        assert!(
            matches!(oe.as_subscribe_update().update_oneof, Some(UpdateOneof::OrderEpochSeal(e)) if e.reason == Some(1)),
            "expected OrderEpochSeal after Rooted"
        );
        assert!(
            matches!(he.as_subscribe_update().update_oneof, Some(UpdateOneof::TrackedHistoryEpochSeal(e)) if e.reason == Some(1) && e.end_slot_exclusive == Some(102)),
            "expected TrackedHistoryEpochSeal after Rooted"
        );
        assert!(
            matches!(oa.as_subscribe_update().update_oneof, Some(UpdateOneof::OrderCoverageAck(a)) if a.active_from_slot == Some(102) && a.keys[0].active_from_slot == Some(100)),
            "expected OrderCoverageAck after Rooted"
        );
        assert!(
            matches!(ha.as_subscribe_update().update_oneof, Some(UpdateOneof::TrackedHistoryAck(a)) if a.switch_slot == Some(102)),
            "expected TrackedHistoryAck after Rooted"
        );
        let out102 = through_bank(&mut c).await;
        assert!(
            !out102.iter().any(|u| matches!(
                u.as_subscribe_update().update_oneof,
                Some(UpdateOneof::OrderGap(_) | UpdateOneof::TrackedHistoryGap(_))
            )),
            "no gap after replace cutover"
        );
        c.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("disconnect");
        c.2.await.expect("client task");
    }
    #[tokio::test]
    async fn p1_dead_before_rooted_emits_gap_instead_of_replace_seal() {
        let b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        let mut c = spawn(b.clone());
        let old = ready(&mut c, &paired(request(true))).await;
        let slot100 = ingress_accounts(&b, 100);
        publish(&b, 100, slot100, 1);
        through_bank(&mut c).await;
        let mut fork_account = fixtures::simple_message_account(
            Pubkey::new_from_array([1; 32]),
            Pubkey::default(),
        );
        {
            let raw = Arc::make_mut(&mut fork_account);
            raw.slot = 101;
            raw.bank_id = Some(9001);
            raw.account.write_version = 10;
        }
        b.observe_callback(101);
        let mut guard = b.history.enter(
            101,
            Some(9001),
            Some(fork_account.account.pubkey.to_bytes()),
            false,
            false,
            true,
        );
        guard.attach(&fork_account);
        drop(guard);
        b.history.retain(&fork_account);
        let mut replacement = request(true);
        let order = replacement.order_writes.as_mut().expect("order");
        order.request_version = Some(2);
        order.previous_epoch = old.context.as_ref().map(|c| c.source_epoch.clone());
        order.tracked_keys.push(vec![2; 32]);
        order.request_sha256 = request_digest(order);
        replacement
            .accounts
            .get_mut("accounts")
            .expect("accounts")
            .account
            .push(Pubkey::new_from_array([2; 32]).to_string());
        replacement = paired(replacement);
        c.0.send(Ok((None, filter(&replacement))))
            .expect("replace");
        assert!(matches!(
            read(&mut c.1).await.message,
            FilteredUpdateOneof::OwnerRejectExemption(_)
        ));
        // Dead hits ingress before the client loop consumes the broadcast Dead,
        // then Rooted marks (101, 9001) abandoned before tick() runs.
        drop(b.history.enter(101, None, None, true, false, false));
        b.history.rooted(100, Some(99), 100);
        b.history.rooted(102, Some(100), 102);
        let first = tokio::time::timeout(Duration::from_secs(3), c.1.recv())
            .await
            .expect("tick must emit gap instead of hanging")
            .expect("stream open")
            .expect("first gap update");
        let second = read(&mut c.1).await;
        assert!(
            matches!(
                first.as_subscribe_update().update_oneof,
                Some(UpdateOneof::OrderGap(ref g)) if g.slot == Some(101) && g.bank_id == Some(9001)
            ),
            "expected OrderGap for Dead bank (101, 9001), got {:?}",
            first.as_subscribe_update().update_oneof
        );
        assert!(
            matches!(
                second.as_subscribe_update().update_oneof,
                Some(UpdateOneof::TrackedHistoryGap(ref g)) if g.slot == Some(101) && g.bank_id == Some(9001)
            ),
            "expected TrackedHistoryGap for Dead bank (101, 9001), got {:?}",
            second.as_subscribe_update().update_oneof
        );
        c.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("disconnect");
        c.2.await.expect("client task");
    }
    #[tokio::test]
    async fn history_and_order_only_share_original_watcher_limit() {
        let mut b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        b.order_integrity = Arc::new(crate::order_integrity::OrderIntegrity::new(
            crate::plugin::filter::limits::FilterLimitsOrder {
                max_watchers: 1,
                ..Default::default()
            },
        ));
        let mut paired_client = spawn(b.clone());
        ready(&mut paired_client, &paired(request(true))).await;
        let mut legacy_client = spawn(b.clone());
        legacy_client
            .0
            .send(Ok((None, filter(&request(true)))))
            .expect("second B client");
        let first = read(&mut legacy_client.1).await;
        let second = read(&mut legacy_client.1).await;
        assert!(
            [first, second].iter().any(|u| matches!(
                u.as_subscribe_update().update_oneof,
                Some(UpdateOneof::OrderRejected(_))
            )),
            "history already owns the sole original B watcher"
        );
        paired_client.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("paired disconnect");
        legacy_client.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("legacy disconnect");
        paired_client.2.await.expect("paired task");
        legacy_client.2.await.expect("legacy task");
    }
    #[tokio::test]
    async fn limits_above_hard_max_reject_history_and_keep_a_filter() {
        let mut b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        b.order_integrity = Arc::new(crate::order_integrity::OrderIntegrity::new(
            crate::plugin::filter::limits::FilterLimitsOrder {
                max_transactions_per_bank: 65537,
                ..Default::default()
            },
        ));
        let mut c = spawn(b.clone());
        c.0.send(Ok((None, filter(&paired(request(true))))))
            .expect("paired request");
        assert!(matches!(
            read(&mut c.1).await.message,
            FilteredUpdateOneof::OwnerRejectExemption(_)
        ));
        assert!(matches!(
            read(&mut c.1).await.as_subscribe_update().update_oneof,
            Some(UpdateOneof::TrackedHistoryRejected(_))
        ));
        meta(&b, 100);
        assert!(
            matches!(
                read(&mut c.1).await.message,
                FilteredUpdateOneof::BlockMeta(_)
            ),
            "A filter remains installed"
        );
        c.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("disconnect");
        c.2.await.expect("client task");
    }
    #[tokio::test]
    async fn large_a_metadata_is_not_charged_as_compact_b_payload() {
        let b = SubscriberChannels::new(64, 64, 64);
        b.observe_callback(99);
        let mut c = spawn(b.clone());
        ready(&mut c, &paired(request(true))).await;
        let mut content = ingress_accounts(&b, 100);
        if let Message::Transaction(tx) = &mut content[1] {
            Arc::make_mut(tx).transaction.meta.log_messages = vec!["x".repeat(4 * 1024 * 1024 + 1)];
        }
        publish(&b, 100, content, 1);
        let emitted = through_bank(&mut c).await;
        assert!(emitted.iter().any(|u| matches!(
            u.as_subscribe_update().update_oneof,
            Some(UpdateOneof::TransactionOrder(_))
        ) && u.encoded_len() < 4096));
        c.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("disconnect");
        c.2.await.expect("client task");
    }
    #[tokio::test]
    async fn a_wire_subsequence_is_equal_under_history_pressure_stop_gc_and_control_races() {
        for scenario in [
            "retention_limit",
            "queue_full",
            "stop",
            "gc_floor",
            "control_rejection",
        ] {
            let mut b = SubscriberChannels::new(64, 64, 64);
            b.observe_callback(99);
            if scenario == "queue_full" {
                b.order_integrity = Arc::new(crate::order_integrity::OrderIntegrity::new(
                    crate::plugin::filter::limits::FilterLimitsOrder {
                        queue_bytes: 1024,
                        ..Default::default()
                    },
                ));
            }
            let a = SubscriberChannels::new(64, 64, 64);
            a.observe_callback(99);
            let mut on = spawn(b.clone());
            let mut off = spawn(a.clone());
            let ack = ready(&mut on, &paired(request(true))).await;
            install(&mut off, &request(false)).await;
            let hold = if scenario == "retention_limit" {
                Some(
                    b.history
                        .reserve(59 * 1024 * 1024)
                        .expect("reserve pressure"),
                )
            } else {
                None
            };
            if scenario == "gc_floor" {
                b.history.gc(101);
            }
            if scenario == "stop" || scenario == "control_rejection" {
                let close = SubscribeRequest {
                    order_close: Some(SubscribeRequestOrderClose {
                        context: ack.context.clone(),
                        tracked_keys_sha256: ack.tracked_keys_sha256.clone(),
                    }),
                    tracked_history_close: if scenario == "stop" {
                        Some(SubscribeRequestTrackedHistoryClose {
                            context: ack.context.clone(),
                            tracked_keys_sha256: ack.tracked_keys_sha256.clone(),
                        })
                    } else {
                        None
                    },
                    ..Default::default()
                };
                on.0.send(Ok((None, Filter::order_control(close))))
                    .expect("control");
                if scenario == "stop" {
                    assert!(matches!(
                        read(&mut on.1).await.as_subscribe_update().update_oneof,
                        Some(UpdateOneof::OrderEpochSeal(_))
                    ));
                    assert!(matches!(
                        read(&mut on.1).await.as_subscribe_update().update_oneof,
                        Some(UpdateOneof::TrackedHistoryEpochSeal(_))
                    ));
                } else {
                    assert!(matches!(
                        read(&mut on.1).await.as_subscribe_update().update_oneof,
                        Some(UpdateOneof::TrackedHistoryRejected(_))
                    ));
                }
            }
            let mut content = group_content(100, scenario == "queue_full");
            if scenario == "retention_limit" {
                if let Message::Account(account) = &mut content[0] {
                    Arc::make_mut(account).account.data = bytes::Bytes::from(vec![7; 1024 * 1024]);
                }
            }
            for source in &content {
                let (bank, key, data) = match source {
                    Message::Account(account) => (
                        account.bank_id,
                        Some(account.account.pubkey.to_bytes()),
                        true,
                    ),
                    Message::Transaction(tx) => (Some(tx.bank_id), None, true),
                    _ => panic!("source fixture"),
                };
                b.observe_callback(100);
                let mut guard = b.history.enter(100, bank, key, false, false, data);
                if let Message::Account(account) = source {
                    guard.attach(account);
                }
                drop(guard);
                if let Message::Account(account) = source {
                    b.history.retain(account);
                }
            }
            b.history.fence((100, 100));
            publish(&b, 100, content.clone(), 1);
            publish(&a, 100, content, 1);
            let mut actual = Vec::new();
            let mut gap = false;
            while actual.len() < 5 {
                let update = read(&mut on.1).await;
                if matches!(
                    update.as_subscribe_update().update_oneof,
                    Some(UpdateOneof::TrackedHistoryGap(_))
                ) {
                    gap = true;
                }
                if !matches!(update.message, FilteredUpdateOneof::Order(_)) {
                    actual.push(update.encode_to_vec());
                }
            }
            let mut expected = Vec::new();
            for _ in 0..5 {
                expected.push(read(&mut off.1).await.encode_to_vec());
            }
            assert_eq!(actual, expected, "A wire under {scenario}");
            if matches!(scenario, "retention_limit" | "queue_full" | "gc_floor") {
                while !gap {
                    gap = matches!(
                        read(&mut on.1).await.as_subscribe_update().update_oneof,
                        Some(UpdateOneof::TrackedHistoryGap(_))
                    );
                }
            }
            on.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("on disconnect");
            off.0.send(Err(Disconnect::quiet("client_disconnect"))).expect("off disconnect");
            on.2.await.expect("on task");
            off.2.await.expect("off task");
            drop(hold);
        }
    }
}

#[allow(dead_code, clippy::all)]
#[path = "../tests/fixtures/order_source/live_block_reconstruction_v2.rs"]
mod live_block_reconstruction_v2;

mod live_channel_order_fixture {
    use super::*;
    use crate::plugin::entry::Plugin;
    use agave_geyser_plugin_interface::geyser_plugin_interface::{
        GeyserPlugin, SlotStatus as GeyserSlotStatus,
    };
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};
    use std::{collections::BTreeMap, path::PathBuf};

    // LIVE_ENTRY_AND_RECONSTRUCTION_REFERENCE_BEGIN
    // Verbatim routing from live 5d10ffe4e94c27088ddcf4738e87fe1fdf464a7e:
    // - plugin/entry.rs lines 541-550 (update_bank_status CreatedBank arm)
    // - plugin/entry.rs lines 589-597 (update_slot_status FirstShredReceived/Completed/Dead)
    // - grpc.rs lines 1833-1878 (block_reconstruction_loop)
    fn live_entry_send_message(
        grpc_tx: &mpsc::UnboundedSender<Message>,
        broadcast: &SubscriberChannels,
        message: Message,
    ) {
        broadcast.observe_callback(message.get_slot());
        grpc_tx.send(message).expect("live reference grpc_tx open");
    }

    fn live_entry_update_bank_status(
        grpc_tx: &mpsc::UnboundedSender<Message>,
        broadcast: &SubscriberChannels,
        slot: u64,
        parent: Option<u64>,
        status: &GeyserSlotStatus,
        bank_id: u64,
    ) {
        broadcast.history.observe_callback(slot);
        let _history_ingress = broadcast.history.enter(
            slot,
            Some(bank_id),
            None,
            matches!(status, GeyserSlotStatus::Dead(_)),
            matches!(status, GeyserSlotStatus::Confirmed | GeyserSlotStatus::Rooted),
            false,
        );
        if matches!(status, GeyserSlotStatus::Rooted) {
            broadcast.history.rooted(slot, parent, bank_id);
        }
        let message = Message::Slot(Arc::new(MessageSlot::from_geyser(
            slot,
            parent,
            status,
            Some(bank_id),
        )));
        match status {
            GeyserSlotStatus::Processed | GeyserSlotStatus::Confirmed | GeyserSlotStatus::Rooted => {
                live_entry_send_message(grpc_tx, broadcast, message);
            }
            GeyserSlotStatus::CreatedBank => {
                live_entry_send_message(grpc_tx, broadcast, message.clone());
                let messages = Arc::new(vec![message]);
                broadcast.send(CommitmentLevel::Confirmed, Arc::clone(&messages));
                broadcast.send(CommitmentLevel::Finalized, messages);
            }
            // V18 ADAPT: Agave 4.5.1 delivers Dead via update_bank_status; live entry.rs:589-597
            // routed Dead via send_message + immediate broadcast to Confirmed and Finalized.
            GeyserSlotStatus::Dead(_) => {
                live_entry_send_message(grpc_tx, broadcast, message.clone());
                let messages = Arc::new(vec![message]);
                broadcast.send(CommitmentLevel::Confirmed, Arc::clone(&messages));
                broadcast.send(CommitmentLevel::Finalized, messages);
            }
            variant @ (GeyserSlotStatus::FirstShredReceived | GeyserSlotStatus::Completed) => {
                unreachable!("variant {:?} expected from update_slot_status", variant);
            }
        }
    }

    fn live_entry_update_slot_status(
        grpc_tx: &mpsc::UnboundedSender<Message>,
        broadcast: &SubscriberChannels,
        slot: u64,
        parent: Option<u64>,
        status: &GeyserSlotStatus,
    ) {
        broadcast.history.observe_callback(slot);
        let _history_ingress = broadcast.history.enter(
            slot,
            None,
            None,
            matches!(status, GeyserSlotStatus::Dead(_)),
            false,
            false,
        );
        let message = Message::Slot(Arc::new(MessageSlot::from_geyser(
            slot, parent, status, None,
        )));
        live_entry_send_message(grpc_tx, broadcast, message.clone());
        match status {
            GeyserSlotStatus::FirstShredReceived
            | GeyserSlotStatus::Completed
            | GeyserSlotStatus::Dead(_) => {
                let messages = Arc::new(vec![message]);
                broadcast.send(CommitmentLevel::Confirmed, Arc::clone(&messages));
                broadcast.send(CommitmentLevel::Finalized, messages);
            }
            variant @ (GeyserSlotStatus::Processed
            | GeyserSlotStatus::Confirmed
            | GeyserSlotStatus::Rooted
            | GeyserSlotStatus::CreatedBank) => {
                unreachable!("variant {:?} expected from update_bank_status", variant);
            }
        }
    }

    async fn live_reconstruction_loop_reference(
        mut rx: mpsc::UnboundedReceiver<crate::block_reconstruction::BlockReconstructionMessage>, // V18 ADAPT: path moved
        broadcast: SubscriberChannels,
        relay_tx: mpsc::UnboundedSender<crate::geyser::RelayedItem>, // V18 ADAPT: single processed owner relay
    ) {
        const ALL_COMMITMENT_LEVELS: [CommitmentLevel; 3] = [
            CommitmentLevel::Processed,
            CommitmentLevel::Confirmed,
            CommitmentLevel::Finalized,
        ];
        let mut block_machine = live_block_reconstruction_v2::BlockMachineStorage::new(16);
        block_machine.order_integrity = Some(Arc::clone(&broadcast.order_integrity));
        block_machine.history = Some(Arc::clone(&broadcast.history));
        while let Some(batch) = rx.recv().await {
            match batch {
                crate::block_reconstruction::BlockReconstructionMessage::SealGated(m) => { // V18 ADAPT: Single -> SealGated
                    block_machine.add(m);
                }
                crate::block_reconstruction::BlockReconstructionMessage::BroadcastBatch(ms) => { // V18 ADAPT: Batch -> BroadcastBatch
                    for m in ms.iter() {
                        block_machine.add(m.clone());
                    }
                }
            }
            while let Some((slot_update, frozen_block)) = block_machine.pop_ready_block() {
                let commitment_level = match slot_update.commitment {
                    solana_commitment_config::CommitmentLevel::Processed => CommitmentLevel::Processed,
                    solana_commitment_config::CommitmentLevel::Confirmed => CommitmentLevel::Confirmed,
                    solana_commitment_config::CommitmentLevel::Finalized => CommitmentLevel::Finalized,
                };
                if commitment_level == CommitmentLevel::Confirmed {
                    broadcast
                        .history
                        .authoritative((slot_update.slot, slot_update.bank_id));
                }
                if commitment_level != CommitmentLevel::Processed {
                    let group = if commitment_level == CommitmentLevel::Confirmed
                        && (broadcast.order_integrity.has_watchers() || broadcast.history.enabled())
                    {
                        broadcast
                            .order_integrity
                            .register_bank((slot_update.slot, slot_update.bank_id));
                        let mut bank_group = crate::order_stream::BankGroup::from_block( // V18 ADAPT: live_block_reconstruction_v2::FrozenBank -> MessageBlock
                            &frozen_block.get_message_block(),
                        );
                        bank_group.source_after_seal = !frozen_block.order_source_valid();
                        bank_group.valid &= !bank_group.source_after_seal;
                        Some(crate::order_stream::GroupBoundary::Begin(bank_group))
                    } else {
                        None
                    };
                    broadcast.send_group(commitment_level, frozen_block.messages(), group);
                }

                let mut block_messages = Vec::with_capacity(3);
                block_messages.push(Message::Block(frozen_block.get_message_block()));
                if let Some(block_footer) = frozen_block.get_block_footer() {
                    block_messages.push(Message::BlockFooter(block_footer));
                }
                block_messages.push(Message::BlockMeta(frozen_block.get_block_meta()));
                if commitment_level == CommitmentLevel::Processed { // V18 ADAPT: Processed goes via relay_tx
                    let _ = relay_tx.send(crate::geyser::RelayedItem::Batch(Arc::new(block_messages))); // V18 ADAPT
                } else {
                    broadcast.send(commitment_level, Arc::new(block_messages));
                }

                let slot_message = Message::Slot(Arc::new(MessageSlot {
                    slot: slot_update.slot,
                    parent: slot_update.parent_slot,
                    status: match slot_update.commitment {
                        solana_commitment_config::CommitmentLevel::Processed => SlotStatus::Processed,
                        solana_commitment_config::CommitmentLevel::Confirmed => SlotStatus::Confirmed,
                        solana_commitment_config::CommitmentLevel::Finalized => SlotStatus::Finalized,
                    },
                    dead_error: None,
                    created_at: REVISION_TIMESTAMP,
                    bank_id: Some(slot_update.bank_id),
                }));

                let slot_message_singleton_vec = Arc::new(vec![slot_message]);
                for level in ALL_COMMITMENT_LEVELS {
                    let group = ((broadcast.order_integrity.has_watchers()
                        || broadcast.history.enabled())
                        && level == CommitmentLevel::Confirmed
                        && slot_update.commitment
                            == solana_commitment_config::CommitmentLevel::Confirmed)
                        .then_some(crate::order_stream::GroupBoundary::End {
                            slot: slot_update.slot,
                            bank_id: slot_update.bank_id,
                        });
                    if level == CommitmentLevel::Processed { // V18 ADAPT: Processed goes via relay_tx
                        let _ = relay_tx.send(crate::geyser::RelayedItem::Batch(Arc::clone(
                            &slot_message_singleton_vec,
                        ))); // V18 ADAPT
                    } else {
                        broadcast.send_group(level, Arc::clone(&slot_message_singleton_vec), group);
                    }
                }
            }
        }
    }
    // LIVE_ENTRY_AND_RECONSTRUCTION_REFERENCE_END

    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
    struct RecordedEvent {
        kind: String,
        slot: u64,
        bank_id: Option<u64>,
        status: Option<String>,
        group: Option<String>,
    }

    fn is_lifecycle_status(ev: &RecordedEvent) -> bool {
        ev.kind == "slot"
            && matches!(
                ev.status.as_deref(),
                Some(
                    "CreatedBank"
                        | "FirstShredReceived"
                        | "Completed"
                        | "Dead"
                        | "SlotCreatedBank"
                        | "SlotFirstShredReceived"
                        | "SlotCompleted"
                        | "SlotDead"
                )
            )
    }

    fn compare_partial_order(
        label: &str,
        got: &[RecordedEvent],
        want: &[RecordedEvent],
    ) -> Result<(), String> {
        // 1. Multiset of events is equal.
        fn multiset(evs: &[RecordedEvent]) -> BTreeMap<&RecordedEvent, usize> {
            let mut counts: BTreeMap<&RecordedEvent, usize> = BTreeMap::new();
            for ev in evs {
                *counts.entry(ev).or_insert(0) += 1;
            }
            counts
        }
        if multiset(got) != multiset(want) {
            return Err(format!(
                "{label}: multiset mismatch\n  got={got:?}\n  want={want:?}"
            ));
        }

        // 2. Subsequence without lifecycle statuses is equal in total order (including Begin/End).
        let got_non_lc: Vec<&RecordedEvent> = got.iter().filter(|e| !is_lifecycle_status(e)).collect();
        let want_non_lc: Vec<&RecordedEvent> = want.iter().filter(|e| !is_lifecycle_status(e)).collect();
        if got_non_lc != want_non_lc {
            return Err(format!(
                "{label}: non-lifecycle total-order mismatch\n  got={got_non_lc:?}\n  want={want_non_lc:?}"
            ));
        }

        // 3. Lifecycle statuses keep their relative order among themselves.
        let got_lc: Vec<&RecordedEvent> = got.iter().filter(|e| is_lifecycle_status(e)).collect();
        let want_lc: Vec<&RecordedEvent> = want.iter().filter(|e| is_lifecycle_status(e)).collect();
        if got_lc != want_lc {
            return Err(format!(
                "{label}: lifecycle-only relative-order mismatch\n  got={got_lc:?}\n  want={want_lc:?}"
            ));
        }

        // 4. Each lifecycle status keeps its order relative to every event of the same slot.
        let mut lifecycle_slots: Vec<u64> = want_lc.iter().map(|e| e.slot).collect();
        lifecycle_slots.sort_unstable();
        lifecycle_slots.dedup();
        for slot in lifecycle_slots {
            let got_slot: Vec<&RecordedEvent> = got.iter().filter(|e| e.slot == slot).collect();
            let want_slot: Vec<&RecordedEvent> = want.iter().filter(|e| e.slot == slot).collect();
            if got_slot != want_slot {
                return Err(format!(
                    "{label}: same-slot (slot={slot}) lifecycle-vs-slot-event order mismatch\n  got={got_slot:?}\n  want={want_slot:?}"
                ));
            }
        }
        Ok(())
    }

    fn compare_scenario_contract(got: &ScenarioRecord, want: &ScenarioRecord) -> Result<(), String> {
        let prefix = format!("scenario={} b_enabled={}", got.scenario, got.b_enabled);
        if got.scenario != want.scenario || got.b_enabled != want.b_enabled {
            return Err(format!(
                "{prefix}: metadata mismatch against scenario={} b_enabled={}",
                want.scenario, want.b_enabled
            ));
        }
        if got.channels.processed != want.channels.processed {
            return Err(format!(
                "{prefix} channels.processed total-order mismatch:\n  got={:?}\n  want={:?}",
                got.channels.processed, want.channels.processed
            ));
        }
        if got.subscribers.processed != want.subscribers.processed {
            return Err(format!(
                "{prefix} subscribers.processed total-order mismatch:\n  got={:?}\n  want={:?}",
                got.subscribers.processed, want.subscribers.processed
            ));
        }
        compare_partial_order(
            &format!("{prefix} channels.confirmed"),
            &got.channels.confirmed,
            &want.channels.confirmed,
        )?;
        compare_partial_order(
            &format!("{prefix} channels.finalized"),
            &got.channels.finalized,
            &want.channels.finalized,
        )?;
        compare_partial_order(
            &format!("{prefix} subscribers.confirmed"),
            &got.subscribers.confirmed,
            &want.subscribers.confirmed,
        )?;
        compare_partial_order(
            &format!("{prefix} subscribers.finalized"),
            &got.subscribers.finalized,
            &want.subscribers.finalized,
        )?;
        Ok(())
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct ChannelRecord {
        processed: Vec<RecordedEvent>,
        confirmed: Vec<RecordedEvent>,
        finalized: Vec<RecordedEvent>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct ScenarioRecord {
        scenario: String,
        b_enabled: bool,
        channels: ChannelRecord,
        subscribers: ChannelRecord,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct LiveFixtureFile {
        live_commit: String,
        generator_test: String,
        reference_source_sha256: String,
        scenarios: Vec<ScenarioRecord>,
    }

    fn fixture_path() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/order_source/live-channel-sequences.json")
    }

    fn reference_source_sha256() -> String {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let src = std::fs::read_to_string(manifest_dir.join("src/order_source_tests.rs"))
            .expect("read order_source_tests.rs");
        let r1_start = src
            .find("// LIVE_ORDER_REFERENCE_BEGIN")
            .expect("LIVE_ORDER_REFERENCE_BEGIN");
        let r1_end = src
            .find("// LIVE_ORDER_REFERENCE_END")
            .expect("LIVE_ORDER_REFERENCE_END");
        let r2_start = src
            .find("// LIVE_ENTRY_AND_RECONSTRUCTION_REFERENCE_BEGIN")
            .expect("LIVE_ENTRY_AND_RECONSTRUCTION_REFERENCE_BEGIN");
        let r2_end = src
            .find("// LIVE_ENTRY_AND_RECONSTRUCTION_REFERENCE_END")
            .expect("LIVE_ENTRY_AND_RECONSTRUCTION_REFERENCE_END");
        let live_bm = std::fs::read(
            manifest_dir.join("tests/fixtures/order_source/live_block_reconstruction_v2.rs"),
        )
        .expect("read live_block_reconstruction_v2.rs");
        let mut hasher = Sha256::new();
        hasher.update(&src.as_bytes()[r1_start..r1_end]);
        hasher.update(&src.as_bytes()[r2_start..r2_end]);
        hasher.update(&live_bm);
        format!("{:x}", hasher.finalize())
    }

    fn bank_sysvars_and_data(slot: u64, bank_id: u64) -> (Vec<Message>, Vec<Message>) {
        let mut head = Vec::new();
        for key in crate::block_reconstruction::block_machine::MUST_HAVE_SYSVAR_ACCOUNTS {
            let mut a = fixtures::simple_message_account(key, Pubkey::default());
            let m = Arc::make_mut(&mut a);
            m.slot = slot;
            m.bank_id = Some(bank_id);
            m.created_at = REVISION_TIMESTAMP;
            head.push(Message::Account(a));
        }
        let mut content = group_content(slot, false);
        for m in &mut content {
            match m {
                Message::Account(a) => {
                    let a = Arc::make_mut(a);
                    a.bank_id = Some(bank_id);
                    a.created_at = REVISION_TIMESTAMP;
                }
                Message::Transaction(t) => {
                    let t = Arc::make_mut(t);
                    t.bank_id = bank_id;
                    t.created_at = REVISION_TIMESTAMP;
                }
                _ => {}
            }
        }
        let mut acc = Vec::new();
        let mut rest = Vec::new();
        for m in content {
            if matches!(m, Message::Account(_)) {
                acc.push(m);
            } else {
                rest.push(m);
            }
        }
        head.extend(acc);
        let mut entry = fixtures::message_entry(slot, 0);
        let e = Arc::make_mut(&mut entry);
        e.bank_id = bank_id;
        e.created_at = REVISION_TIMESTAMP;
        e.executed_transaction_count = 1;
        rest.push(Message::Entry(entry));
        (head, rest)
    }

    fn bank_meta(slot: u64, parent_slot: u64, bank_id: u64) -> Message {
        let mut meta = fixtures::message_block_meta(slot);
        let m = Arc::make_mut(&mut meta);
        m.created_at = REVISION_TIMESTAMP;
        m.block_meta.parent_slot = parent_slot;
        m.block_meta.bank_id = bank_id;
        m.block_meta.executed_transaction_count = 1;
        m.block_meta.entries_count = 1;
        Message::BlockMeta(meta)
    }

    enum Step {
        BankStatus {
            slot: u64,
            parent: Option<u64>,
            status: GeyserSlotStatus,
            bank_id: u64,
        },
        SlotStatus {
            slot: u64,
            parent: Option<u64>,
            status: GeyserSlotStatus,
        },
        Data(Message),
        WaitProcessedSlot {
            slot: u64,
            status: SlotStatus,
            bank_id: Option<u64>,
        },
        WaitProcessedTx(u64),
        WaitProcessedAccount {
            slot: u64,
            bank_id: u64,
        },
        WaitConfirmedSlot {
            slot: u64,
            status: SlotStatus,
            bank_id: Option<u64>,
        },
        WaitAllFinalized(u64),
        Settle,
    }

    fn build_scenarios() -> Vec<(&'static str, Vec<Step>)> {
        let push_bank_open_and_data = |steps: &mut Vec<Step>, slot: u64, parent: u64, bank_id: u64| {
            let (head, rest) = bank_sysvars_and_data(slot, bank_id);
            steps.push(Step::BankStatus {
                slot,
                parent: Some(parent),
                status: GeyserSlotStatus::CreatedBank,
                bank_id,
            });
            steps.push(Step::WaitProcessedSlot {
                slot,
                status: SlotStatus::CreatedBank,
                bank_id: Some(bank_id),
            });
            for m in head {
                steps.push(Step::Data(m));
            }
            for m in rest {
                steps.push(Step::Data(m));
            }
            steps.push(Step::WaitProcessedTx(slot));
            steps.push(Step::Data(bank_meta(slot, parent, bank_id)));
        };

        // 1. One bank going Processed -> Confirmed -> Finalized
        let mut s1 = Vec::new();
        push_bank_open_and_data(&mut s1, 10, 9, 10);
        s1.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Processed,
            bank_id: 10,
        });
        s1.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Processed,
            bank_id: Some(10),
        });
        s1.push(Step::Settle);
        s1.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Confirmed,
            bank_id: 10,
        });
        s1.push(Step::WaitConfirmedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(10),
        });
        s1.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(10),
        });
        s1.push(Step::Settle);
        s1.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Rooted,
            bank_id: 10,
        });
        s1.push(Step::WaitAllFinalized(10));

        // 2. Two banks of same slot: bank 100 abandoned, bank 101 confirmed (replacement)
        let mut s2 = Vec::new();
        push_bank_open_and_data(&mut s2, 10, 9, 100);
        s2.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Processed,
            bank_id: 100,
        });
        s2.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Processed,
            bank_id: Some(100),
        });
        s2.push(Step::Settle);
        push_bank_open_and_data(&mut s2, 10, 9, 101);
        s2.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Processed,
            bank_id: 101,
        });
        s2.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Processed,
            bank_id: Some(101),
        });
        s2.push(Step::Settle);
        s2.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Confirmed,
            bank_id: 101,
        });
        s2.push(Step::WaitConfirmedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(101),
        });
        s2.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(101),
        });
        s2.push(Step::Settle);
        s2.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Rooted,
            bank_id: 101,
        });
        s2.push(Step::WaitAllFinalized(10));

        // 3. Dead slot (slot 10 bank 100 dies), followed by slot 11 completing
        let mut s3 = vec![
            Step::BankStatus {
                slot: 10,
                parent: Some(9),
                status: GeyserSlotStatus::CreatedBank,
                bank_id: 100,
            },
            Step::WaitProcessedSlot {
                slot: 10,
                status: SlotStatus::CreatedBank,
                bank_id: Some(100),
            },
            Step::BankStatus {
                slot: 10,
                parent: Some(9),
                status: GeyserSlotStatus::Dead("dead-test".to_owned()),
                bank_id: 100,
            },
            Step::WaitProcessedSlot {
                slot: 10,
                status: SlotStatus::Dead,
                bank_id: Some(100),
            },
            Step::Settle,
        ];
        push_bank_open_and_data(&mut s3, 11, 9, 110);
        s3.push(Step::BankStatus {
            slot: 11,
            parent: Some(9),
            status: GeyserSlotStatus::Processed,
            bank_id: 110,
        });
        s3.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::Processed,
            bank_id: Some(110),
        });
        s3.push(Step::Settle);
        s3.push(Step::BankStatus {
            slot: 11,
            parent: Some(9),
            status: GeyserSlotStatus::Confirmed,
            bank_id: 110,
        });
        s3.push(Step::WaitConfirmedSlot {
            slot: 11,
            status: SlotStatus::Confirmed,
            bank_id: Some(110),
        });
        s3.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::Confirmed,
            bank_id: Some(110),
        });
        s3.push(Step::Settle);
        s3.push(Step::BankStatus {
            slot: 11,
            parent: Some(9),
            status: GeyserSlotStatus::Rooted,
            bank_id: 110,
        });
        s3.push(Step::WaitAllFinalized(11));

        // 4. Confirmed arrives before the bank seals
        let mut s4 = Vec::new();
        let (head4, rest4) = bank_sysvars_and_data(10, 10);
        s4.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::CreatedBank,
            bank_id: 10,
        });
        s4.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::CreatedBank,
            bank_id: Some(10),
        });
        s4.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Confirmed,
            bank_id: 10,
        });
        s4.push(Step::Settle);
        for m in head4 {
            s4.push(Step::Data(m));
        }
        for m in rest4 {
            s4.push(Step::Data(m));
        }
        s4.push(Step::WaitProcessedTx(10));
        s4.push(Step::Data(bank_meta(10, 9, 10)));
        s4.push(Step::WaitConfirmedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(10),
        });
        s4.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(10),
        });
        s4.push(Step::Settle);
        s4.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Rooted,
            bank_id: 10,
        });
        s4.push(Step::WaitAllFinalized(10));

        // 5. Child confirmed whose parent has no own Confirmed (case 3 in plugin/entry.rs)
        let mut s5 = Vec::new();
        push_bank_open_and_data(&mut s5, 10, 9, 10);
        s5.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Processed,
            bank_id: 10,
        });
        s5.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Processed,
            bank_id: Some(10),
        });
        s5.push(Step::Settle);
        push_bank_open_and_data(&mut s5, 11, 10, 11);
        s5.push(Step::BankStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::Processed,
            bank_id: 11,
        });
        s5.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::Processed,
            bank_id: Some(11),
        });
        s5.push(Step::Settle);
        s5.push(Step::BankStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::Confirmed,
            bank_id: 11,
        });
        s5.push(Step::WaitConfirmedSlot {
            slot: 11,
            status: SlotStatus::Confirmed,
            bank_id: Some(11),
        });
        s5.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::Confirmed,
            bank_id: Some(11),
        });
        s5.push(Step::Settle);
        s5.push(Step::BankStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::Rooted,
            bank_id: 11,
        });
        s5.push(Step::WaitAllFinalized(11));

        // 6. FirstShredReceived / Completed interleaved with another bank's data
        let mut s6 = Vec::new();
        let (head6a, rest6a) = bank_sysvars_and_data(10, 10);
        s6.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::CreatedBank,
            bank_id: 10,
        });
        s6.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::CreatedBank,
            bank_id: Some(10),
        });
        for m in head6a {
            s6.push(Step::Data(m));
        }
        s6.push(Step::WaitProcessedAccount {
            slot: 10,
            bank_id: 10,
        });
        s6.push(Step::SlotStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::FirstShredReceived,
        });
        s6.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::FirstShredReceived,
            bank_id: None,
        });
        s6.push(Step::SlotStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::Completed,
        });
        s6.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::Completed,
            bank_id: None,
        });
        s6.push(Step::Settle);
        for m in rest6a {
            s6.push(Step::Data(m));
        }
        s6.push(Step::WaitProcessedTx(10));
        s6.push(Step::Data(bank_meta(10, 9, 10)));
        s6.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Processed,
            bank_id: 10,
        });
        s6.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Processed,
            bank_id: Some(10),
        });
        s6.push(Step::Settle);
        s6.push(Step::BankStatus {
            slot: 10,
            parent: Some(9),
            status: GeyserSlotStatus::Confirmed,
            bank_id: 10,
        });
        s6.push(Step::WaitConfirmedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(10),
        });
        s6.push(Step::WaitProcessedSlot {
            slot: 10,
            status: SlotStatus::Confirmed,
            bank_id: Some(10),
        });
        s6.push(Step::Settle);
        push_bank_open_and_data(&mut s6, 11, 10, 11);
        s6.push(Step::BankStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::Processed,
            bank_id: 11,
        });
        s6.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::Processed,
            bank_id: Some(11),
        });
        s6.push(Step::Settle);
        s6.push(Step::BankStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::Confirmed,
            bank_id: 11,
        });
        s6.push(Step::WaitConfirmedSlot {
            slot: 11,
            status: SlotStatus::Confirmed,
            bank_id: Some(11),
        });
        s6.push(Step::WaitProcessedSlot {
            slot: 11,
            status: SlotStatus::Confirmed,
            bank_id: Some(11),
        });
        s6.push(Step::Settle);
        s6.push(Step::BankStatus {
            slot: 11,
            parent: Some(10),
            status: GeyserSlotStatus::Rooted,
            bank_id: 11,
        });
        s6.push(Step::WaitAllFinalized(11));

        vec![
            ("s1_single_bank_p_c_f", s1),
            ("s2_two_banks_replacement", s2),
            ("s3_dead_slot", s3),
            ("s4_confirmed_before_seal", s4),
            ("s5_child_confirmed_retroactive_parent", s5),
            ("s6_first_shred_completed_interleaved", s6),
        ]
    }

    fn subscriber_request(commitment: CommitmentLevel, b_enabled: bool) -> SubscribeRequest {
        let key = Pubkey::new_from_array([1; 32]).to_string();
        let mut r = SubscribeRequest {
            commitment: Some(commitment as i32),
            accounts: HashMap::from([(
                "accounts".into(),
                SubscribeRequestFilterAccounts {
                    account: vec![key],
                    include_owner_rejected: Some(true),
                    ..Default::default()
                },
            )]),
            transactions: HashMap::from([(
                "txs".into(),
                SubscribeRequestFilterTransactions::default(),
            )]),
            blocks_meta: HashMap::from([("meta".into(), SubscribeRequestFilterBlocksMeta {})]),
            slots: HashMap::from([(
                "slots".into(),
                SubscribeRequestFilterSlots {
                    filter_by_commitment: Some(false),
                    interslot_updates: Some(true),
                },
            )]),
            ..Default::default()
        };
        if b_enabled && commitment == CommitmentLevel::Confirmed {
            let mut order = SubscribeRequestOrderWrites {
                protocol_version: Some(1),
                request_version: Some(1),
                tracked_keys: vec![vec![1; 32]],
                ..Default::default()
            };
            order.request_sha256 = request_digest(&order);
            r.order_writes = Some(order);
        }
        r
    }

    fn record_message(m: &Message, group: Option<&crate::order_stream::GroupBoundary>) -> RecordedEvent {
        let group_str = group.map(|g| match g {
            crate::order_stream::GroupBoundary::Begin(_) => "Begin".to_owned(),
            crate::order_stream::GroupBoundary::End { .. } => "End".to_owned(),
        });
        match m {
            Message::Account(a) => RecordedEvent {
                kind: "account".to_owned(),
                slot: a.slot,
                bank_id: a.bank_id,
                status: None,
                group: group_str,
            },
            Message::Transaction(t) => RecordedEvent {
                kind: "transaction".to_owned(),
                slot: t.slot,
                bank_id: Some(t.bank_id),
                status: None,
                group: group_str,
            },
            Message::Entry(e) => RecordedEvent {
                kind: "entry".to_owned(),
                slot: e.slot,
                bank_id: Some(e.bank_id),
                status: None,
                group: group_str,
            },
            Message::Block(b) => RecordedEvent {
                kind: "block".to_owned(),
                slot: b.meta.slot,
                bank_id: Some(b.meta.bank_id),
                status: None,
                group: group_str,
            },
            Message::BlockFooter(f) => RecordedEvent {
                kind: "block_footer".to_owned(),
                slot: f.slot,
                bank_id: Some(f.bank_id),
                status: None,
                group: group_str,
            },
            Message::BlockMeta(bm) => RecordedEvent {
                kind: "block_meta".to_owned(),
                slot: bm.slot,
                bank_id: Some(bm.bank_id),
                status: None,
                group: group_str,
            },
            Message::Slot(s) => RecordedEvent {
                kind: "slot".to_owned(),
                slot: s.slot,
                bank_id: s.bank_id,
                status: Some(format!("{:?}", s.status)),
                group: group_str,
            },
            Message::DeshredTransaction(d) => RecordedEvent {
                kind: "deshred_transaction".to_owned(),
                slot: d.slot,
                bank_id: None,
                status: None,
                group: group_str,
            },
            Message::DeshredUpdateParent(d) => RecordedEvent {
                kind: "deshred_update_parent".to_owned(),
                slot: d.update_parent.slot,
                bank_id: None,
                status: None,
                group: group_str,
            },
            Message::EntryUpdateParent(e) => RecordedEvent {
                kind: "entry_update_parent".to_owned(),
                slot: e.update_parent.slot,
                bank_id: None,
                status: None,
                group: group_str,
            },
        }
    }

    fn record_subscriber_update(u: &FilteredUpdate) -> Option<RecordedEvent> {
        let wire = u.as_subscribe_update();
        match wire.update_oneof? {
            UpdateOneof::Account(a) => Some(RecordedEvent {
                kind: "account".to_owned(),
                slot: a.slot,
                bank_id: a.bank_id,
                status: None,
                group: None,
            }),
            UpdateOneof::Transaction(t) => Some(RecordedEvent {
                kind: "transaction".to_owned(),
                slot: t.slot,
                bank_id: Some(t.bank_id),
                status: None,
                group: None,
            }),
            UpdateOneof::BlockMeta(m) => Some(RecordedEvent {
                kind: "block_meta".to_owned(),
                slot: m.slot,
                bank_id: Some(m.bank_id),
                status: None,
                group: None,
            }),
            UpdateOneof::Slot(s) => {
                let status = yellowstone_grpc_proto::geyser::SlotStatus::try_from(s.status)
                    .map(|st| format!("{st:?}"))
                    .unwrap_or_else(|_| format!("Unknown({})", s.status));
                Some(RecordedEvent {
                    kind: "slot".to_owned(),
                    slot: s.slot,
                    bank_id: s.bank_id,
                    status: Some(status),
                    group: None,
                })
            }
            UpdateOneof::TransactionOrder(o) => Some(RecordedEvent {
                kind: "transaction_order".to_owned(),
                slot: o.slot.unwrap_or(0),
                bank_id: o.bank_id,
                status: None,
                group: None,
            }),
            UpdateOneof::OrderSlotSeal(s) => Some(RecordedEvent {
                kind: "order_slot_seal".to_owned(),
                slot: s.slot.unwrap_or(0),
                bank_id: s.bank_id,
                status: None,
                group: None,
            }),
            UpdateOneof::OrderGap(g) => Some(RecordedEvent {
                kind: "order_gap".to_owned(),
                slot: g.slot.unwrap_or(0),
                bank_id: g.bank_id,
                status: g.reason.map(|r| format!("{r}")),
                group: None,
            }),
            UpdateOneof::OwnerRejectExemption(_)
            | UpdateOneof::OrderCoverageAck(_)
            | UpdateOneof::Ping(_)
            | UpdateOneof::Pong(_) => None,
            other => Some(RecordedEvent {
                kind: format!("{other:?}"),
                slot: 0,
                bank_id: None,
                status: None,
                group: None,
            }),
        }
    }

    fn drain_envelope_rx(
        rx: &mut broadcast::Receiver<crate::order_stream::BroadcastEnvelope>,
        out: &mut Vec<RecordedEvent>,
    ) {
        while let Ok(env) = rx.try_recv() {
            let len = env.messages.len();
            for (idx, m) in env.messages.iter().enumerate() {
                // Attach Begin on the first message of the batch and End on the last message of the batch.
                let group = match env.group.as_ref() {
                    Some(g @ crate::order_stream::GroupBoundary::Begin(_)) if idx == 0 => Some(g),
                    Some(g @ crate::order_stream::GroupBoundary::End { .. }) if idx + 1 == len => {
                        Some(g)
                    }
                    _ => None,
                };
                out.push(record_message(m, group));
            }
        }
    }

    async fn wait_envelope_until<F>(
        rx: &mut broadcast::Receiver<crate::order_stream::BroadcastEnvelope>,
        out: &mut Vec<RecordedEvent>,
        mut pred: F,
    ) where
        F: FnMut(&RecordedEvent) -> bool,
    {
        drain_envelope_rx(rx, out);
        if out.iter().any(&mut pred) {
            return;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let env = rx.recv().await.expect("channel open");
                let len = env.messages.len();
                let mut matched = false;
                for (idx, m) in env.messages.iter().enumerate() {
                    let group = match env.group.as_ref() {
                        Some(g @ crate::order_stream::GroupBoundary::Begin(_)) if idx == 0 => {
                            Some(g)
                        }
                        Some(g @ crate::order_stream::GroupBoundary::End { .. })
                            if idx + 1 == len =>
                        {
                            Some(g)
                        }
                        _ => None,
                    };
                    let rec = record_message(m, group);
                    if pred(&rec) {
                        matched = true;
                    }
                    out.push(rec);
                }
                if matched {
                    break;
                }
            }
        })
        .await
        .expect("timed out waiting for channel milestone");
    }

    async fn drain_subscriber_until_finalized(
        label: &str,
        rx: &mut LoadAwareReceiver<TonicResult<FilteredUpdate>>,
        target_slot: u64,
        wait_order_seal_slot: Option<u64>,
    ) -> Vec<RecordedEvent> {
        let mut out = Vec::new();
        let mut saw_finalized = false;
        let mut saw_seal = wait_order_seal_slot.is_none();
        let deadline = tokio::time::timeout(Duration::from_secs(3), async {
            while !(saw_finalized && saw_seal) {
                let u = rx
                    .recv()
                    .await
                    .expect("subscriber stream open")
                    .expect("subscriber transport healthy");
                if let Some(ev) = record_subscriber_update(&u) {
                    if ev.kind == "slot"
                        && ev.slot == target_slot
                        && ev.status.as_deref() == Some("SlotFinalized")
                    {
                        saw_finalized = true;
                    }
                    if let Some(seal_slot) = wait_order_seal_slot {
                        if (ev.kind == "order_slot_seal" && ev.slot == seal_slot)
                            || ev.kind == "order_gap"
                        {
                            saw_seal = true;
                        }
                    }
                    out.push(ev);
                }
            }
        })
        .await;
        assert!(
            deadline.is_ok(),
            "timed out waiting for subscriber terminal event ({label}, target_slot={target_slot}, wait_seal={wait_order_seal_slot:?}, saw_finalized={saw_finalized}, saw_seal={saw_seal}): got={out:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        while let Ok(Some(Ok(u))) =
            tokio::time::timeout(Duration::from_millis(5), rx.recv()).await
        {
            if let Some(ev) = record_subscriber_update(&u) {
                out.push(ev);
            }
        }
        out
    }

    async fn run_scenario(
        name: &str,
        steps: &[Step],
        b_enabled: bool,
        use_live_reference: bool,
    ) -> ScenarioRecord {
        let mut broadcast = SubscriberChannels::new(256, 256, 256);
        broadcast.revision_timestamp = Some(REVISION_TIMESTAMP);
        broadcast.observe_callback(9);

        // Subscribe raw channel observers BEFORE starting any tasks.
        let mut rx_p = broadcast.subscribe(CommitmentLevel::Processed);
        let mut rx_c = broadcast.subscribe(CommitmentLevel::Confirmed);
        let mut rx_f = broadcast.subscribe(CommitmentLevel::Finalized);

        // Spawn 3 real client_loop subscribers (filter_by_commitment=false on all 3).
        let mut sub_p = spawn(broadcast.clone());
        let mut sub_c = spawn(broadcast.clone());
        let mut sub_f = spawn(broadcast.clone());
        install(&mut sub_p, &subscriber_request(CommitmentLevel::Processed, false)).await;
        install(&mut sub_c, &subscriber_request(CommitmentLevel::Confirmed, b_enabled)).await;
        install(&mut sub_f, &subscriber_request(CommitmentLevel::Finalized, false)).await;

        let (grpc_tx, grpc_rx) = mpsc::unbounded_channel();
        let (reconstruct_tx, reconstruct_rx) = mpsc::unbounded_channel();
        let (_geyser_idx_tx, geyser_idx_rx) = mpsc::unbounded_channel();
        let (_recon_idx_tx, recon_idx_rx) = mpsc::unbounded_channel();
        let (relay_tx, relay_rx) = mpsc::unbounded_channel();
        let (bank_thread, bank_thread_handle) = BankThread::spawn().expect("bank thread");

        let ingress = tokio::spawn(GrpcService::geyser_loop(
            crate::stream::tokio::BatchStreamUnboundedReceiver::new(grpc_rx),
            broadcast.clone(),
            geyser_idx_rx,
            relay_rx,
            reconstruct_tx,
        ));
        let reconstruct = if use_live_reference {
            drop(bank_thread);
            tokio::spawn(live_reconstruction_loop_reference(
                reconstruct_rx,
                broadcast.clone(),
                relay_tx,
            ))
        } else {
            tokio::spawn(GrpcService::block_reconstruction_loop(
                crate::stream::tokio::BatchStreamUnboundedReceiver::new(reconstruct_rx),
                broadcast.clone(),
                recon_idx_rx,
                relay_tx,
                None,
                None,
                16,
                bank_thread,
            ))
        };

        let prod_plugin = if use_live_reference {
            None
        } else {
            Some(Plugin::test_for_order_routing(
                grpc_tx.clone(),
                broadcast.clone(),
            ))
        };

        let mut ch_p = Vec::new();
        let mut ch_c = Vec::new();
        let mut ch_f = Vec::new();
        let mut terminal_slot = 10u64;

        for step in steps {
            match step {
                Step::BankStatus {
                    slot,
                    parent,
                    status,
                    bank_id,
                } => {
                    if let Some(plugin) = &prod_plugin {
                        plugin
                            .update_bank_status(*slot, *parent, status, *bank_id)
                            .expect("prod update_bank_status");
                    } else {
                        live_entry_update_bank_status(
                            &grpc_tx,
                            &broadcast,
                            *slot,
                            *parent,
                            status,
                            *bank_id,
                        );
                    }
                }
                Step::SlotStatus {
                    slot,
                    parent,
                    status,
                } => {
                    if let Some(plugin) = &prod_plugin {
                        plugin
                            .update_slot_status(*slot, *parent, status)
                            .expect("prod update_slot_status");
                    } else {
                        live_entry_update_slot_status(&grpc_tx, &broadcast, *slot, *parent, status);
                    }
                }
                Step::Data(msg) => {
                    if let Some(plugin) = &prod_plugin {
                        plugin.test_send_data(msg.clone());
                    } else {
                        live_entry_send_message(&grpc_tx, &broadcast, msg.clone());
                    }
                }
                Step::WaitProcessedSlot {
                    slot,
                    status,
                    bank_id,
                } => {
                    let want_status = format!("{status:?}");
                    wait_envelope_until(&mut rx_p, &mut ch_p, |e| {
                        e.kind == "slot"
                            && e.slot == *slot
                            && e.status.as_deref() == Some(want_status.as_str())
                            && e.bank_id == *bank_id
                    })
                    .await;
                    drain_envelope_rx(&mut rx_c, &mut ch_c);
                    drain_envelope_rx(&mut rx_f, &mut ch_f);
                }
                Step::WaitProcessedTx(slot) => {
                    wait_envelope_until(&mut rx_p, &mut ch_p, |e| {
                        e.kind == "transaction" && e.slot == *slot
                    })
                    .await;
                }
                Step::WaitProcessedAccount { slot, bank_id } => {
                    wait_envelope_until(&mut rx_p, &mut ch_p, |e| {
                        e.kind == "account" && e.slot == *slot && e.bank_id == Some(*bank_id)
                    })
                    .await;
                }
                Step::WaitConfirmedSlot {
                    slot,
                    status,
                    bank_id,
                } => {
                    let want_status = format!("{status:?}");
                    wait_envelope_until(&mut rx_c, &mut ch_c, |e| {
                        e.kind == "slot"
                            && e.slot == *slot
                            && e.status.as_deref() == Some(want_status.as_str())
                            && e.bank_id == *bank_id
                    })
                    .await;
                    drain_envelope_rx(&mut rx_p, &mut ch_p);
                    drain_envelope_rx(&mut rx_f, &mut ch_f);
                }
                Step::WaitAllFinalized(slot) => {
                    terminal_slot = *slot;
                    for (rx, buf) in [
                        (&mut rx_p, &mut ch_p),
                        (&mut rx_c, &mut ch_c),
                        (&mut rx_f, &mut ch_f),
                    ] {
                        wait_envelope_until(rx, buf, |e| {
                            e.kind == "slot"
                                && e.slot == *slot
                                && e.status.as_deref() == Some("Finalized")
                        })
                        .await;
                    }
                }
                Step::Settle => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    drain_envelope_rx(&mut rx_p, &mut ch_p);
                    drain_envelope_rx(&mut rx_c, &mut ch_c);
                    drain_envelope_rx(&mut rx_f, &mut ch_f);
                }
            }
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
        drain_envelope_rx(&mut rx_p, &mut ch_p);
        drain_envelope_rx(&mut rx_c, &mut ch_c);
        drain_envelope_rx(&mut rx_f, &mut ch_f);

        let sub_ev_p = drain_subscriber_until_finalized(
            &format!("{name}/b={b_enabled}/processed"),
            &mut sub_p.1,
            terminal_slot,
            None,
        )
        .await;
        let sub_ev_c = drain_subscriber_until_finalized(
            &format!("{name}/b={b_enabled}/confirmed"),
            &mut sub_c.1,
            terminal_slot,
            b_enabled.then_some(terminal_slot),
        )
        .await;
        let sub_ev_f = drain_subscriber_until_finalized(
            &format!("{name}/b={b_enabled}/finalized"),
            &mut sub_f.1,
            terminal_slot,
            None,
        )
        .await;

        if let Some(plugin) = prod_plugin {
            plugin.test_shutdown();
        }
        drop(grpc_tx);
        let _ = tokio::time::timeout(Duration::from_secs(2), ingress).await;
        reconstruct.abort();
        sub_p.2.abort();
        sub_c.2.abort();
        sub_f.2.abort();
        bank_thread_handle.stop_and_join();

        ScenarioRecord {
            scenario: name.to_owned(),
            b_enabled,
            channels: ChannelRecord {
                processed: ch_p,
                confirmed: ch_c,
                finalized: ch_f,
            },
            subscribers: ChannelRecord {
                processed: sub_ev_p,
                confirmed: sub_ev_c,
                finalized: sub_ev_f,
            },
        }
    }

    async fn run_all(use_live_reference: bool) -> Vec<ScenarioRecord> {
        let scenarios = build_scenarios();
        let mut records = Vec::new();
        for (name, steps) in &scenarios {
            for b_enabled in [false, true] {
                records.push(run_scenario(name, steps, b_enabled, use_live_reference).await);
            }
        }
        records
    }

    #[tokio::test]
    async fn live_channel_sequences_reference_matches_fixture() {
        let records = run_all(true).await;
        let fixture = LiveFixtureFile {
            live_commit: "5d10ffe4e94c27088ddcf4738e87fe1fdf464a7e".to_owned(),
            generator_test:
                "grpc::order_writes_v1::live_channel_order_fixture::live_channel_sequences_reference_matches_fixture"
                    .to_owned(),
            reference_source_sha256: reference_source_sha256(),
            scenarios: records,
        };
        let path = fixture_path();
        if std::env::var("ORDER_LIVE_VECTORS_REGENERATE").as_deref() == Ok("1") {
            let json =
                serde_json::to_string_pretty(&fixture).expect("serialize live channel fixture");
            std::fs::write(&path, format!("{json}\n")).expect("write live channel fixture");
        }
        let disk: LiveFixtureFile = serde_json::from_slice(
            &std::fs::read(&path).expect("read frozen live-channel-sequences.json"),
        )
        .expect("parse frozen live-channel-sequences.json");
        assert_eq!(fixture.live_commit, disk.live_commit);
        assert_eq!(fixture.generator_test, disk.generator_test);
        assert_eq!(
            fixture.reference_source_sha256, disk.reference_source_sha256,
            "live reference source hash changed relative to frozen fixture"
        );
        assert_eq!(fixture.scenarios.len(), disk.scenarios.len());
        let mut diffs = Vec::new();
        for (got, want) in fixture.scenarios.iter().zip(disk.scenarios.iter()) {
            if let Err(err) = compare_scenario_contract(got, want) {
                diffs.push(err);
            }
        }
        assert!(
            diffs.is_empty(),
            "live reference diverged from frozen fixture under partial-order contract ({} mismatches):\n{}",
            diffs.len(),
            diffs.join("\n---\n")
        );
    }

    #[tokio::test]
    async fn live_channel_sequences_production_matches_fixture() {
        let path = fixture_path();
        let disk: LiveFixtureFile = serde_json::from_slice(
            &std::fs::read(&path).expect("read frozen live-channel-sequences.json"),
        )
        .expect("parse frozen live-channel-sequences.json");
        let actual = run_all(false).await;
        assert_eq!(actual.len(), disk.scenarios.len());
        let mut diffs = Vec::new();
        for (got, want) in actual.iter().zip(disk.scenarios.iter()) {
            if let Err(err) = compare_scenario_contract(got, want) {
                diffs.push(err);
            }
        }
        assert!(
            diffs.is_empty(),
            "production per-channel/subscriber sequences differ from frozen live fixture ({} mismatches):\n{}",
            diffs.len(),
            diffs.join("\n---\n")
        );
    }

    #[rstest::rstest]
    #[case::allowed_cross_slot_lifecycle_shift(
        vec![
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("CreatedBank".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Processed".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 11, bank_id: None, status: Some("FirstShredReceived".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Confirmed".into()), group: None },
        ],
        vec![
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("CreatedBank".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 11, bank_id: None, status: Some("FirstShredReceived".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Processed".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Confirmed".into()), group: None },
        ],
        true,
    )]
    #[case::same_slot_lifecycle_swap(
        vec![
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Processed".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("CreatedBank".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Confirmed".into()), group: None },
        ],
        vec![
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("CreatedBank".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Processed".into()), group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Confirmed".into()), group: None },
        ],
        false,
    )]
    #[case::non_lifecycle_swap(
        vec![
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("CreatedBank".into()), group: None },
            RecordedEvent { kind: "block_meta".into(), slot: 10, bank_id: Some(10), status: None, group: None },
            RecordedEvent { kind: "account".into(), slot: 10, bank_id: Some(10), status: None, group: Some("Begin".into()) },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Confirmed".into()), group: Some("End".into()) },
        ],
        vec![
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("CreatedBank".into()), group: None },
            RecordedEvent { kind: "account".into(), slot: 10, bank_id: Some(10), status: None, group: Some("Begin".into()) },
            RecordedEvent { kind: "block_meta".into(), slot: 10, bank_id: Some(10), status: None, group: None },
            RecordedEvent { kind: "slot".into(), slot: 10, bank_id: Some(10), status: Some("Confirmed".into()), group: Some("End".into()) },
        ],
        false,
    )]
    fn partial_order_comparator_contract(
        #[case] got: Vec<RecordedEvent>,
        #[case] want: Vec<RecordedEvent>,
        #[case] should_pass: bool,
    ) {
        let res = compare_partial_order("unit", &got, &want);
        assert_eq!(
            res.is_ok(),
            should_pass,
            "expected should_pass={should_pass}, got {res:?}"
        );
    }
}
