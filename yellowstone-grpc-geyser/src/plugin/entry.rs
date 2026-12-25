use {
    crate::{
        bank_thread::BankThreadHandle,
        config::Config,
        contact_info::ContactInfoNotification,
        file_watcher::FileWatcher,
        grpc::{GrpcService, SubscriberChannels},
        metrics::{self, incr_geyser_event_dropped, PrometheusService},
        plugin::{
            filter::limits::FilterLimits,
            message::{
                ContactInfoMessage, Message, MessageAccount, MessageBlockFooter, MessageBlockMeta,
                MessageContactInfo, MessageContactInfoRemoved, MessageDeshredTransaction,
                MessageDeshredUpdateParent, MessageEntry, MessageEntryUpdateParent, MessageSlot,
                MessageTransaction,
            },
            owner_reject::OwnerRejectRegistry,
            shm::ShmSubscriptionState,
        },
        stream::tokio::BatchStreamUnboundedReceiver,
        version::VERSION,
    },
    agave_geyser_plugin_interface::geyser_plugin_interface::{
        GeyserPlugin, GeyserPluginError, ReplicaAccountInfoV3, ReplicaAccountInfoVersions,
        ReplicaBlockFooterInfoVersions, ReplicaBlockInfoVersions, ReplicaContactInfoVersions,
        ReplicaDeshredTransactionInfoVersions, ReplicaDeshredUpdateParentInfoVersions,
        ReplicaEntryInfoVersions, ReplicaEntryUpdateParentInfoVersions,
        ReplicaTransactionInfoVersions, Result as PluginResult, SlotStatus,
    },
    arc_swap::ArcSwap,
    solana_clock::{BankId, Slot},
    solana_pubkey::Pubkey,
    std::{
        collections::HashSet,
        concat, env,
        str::FromStr,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc, Mutex, Once,
        },
        time::Duration,
    },
    tokio::{
        runtime::{Builder, Runtime},
        sync::{broadcast, mpsc},
    },
    tokio_rustls::rustls,
    tokio_util::{sync::CancellationToken, task::TaskTracker},
};

/// A loaded plugin's state: its runtime, and the channels its callbacks feed.
///
/// # Examples
///
/// ```ignore
/// // `Plugin::on_load` builds it. A slot status callback then hands its message on:
/// inner.send_message(message.clone());
/// inner.send_deshred_message(message.clone());
/// inner.send_blocks_meta_message(message);
/// ```
#[derive(Debug)]
pub struct PluginInner {
    #[cfg(test)]
    entry_test_pause: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
    runtime: Runtime,
    snapshot_channel: Mutex<Option<crossbeam_channel::Sender<Box<Message>>>>,
    snapshot_channel_closed: AtomicBool,
    filter_limits: FilterLimits,
    grpc_channel: mpsc::UnboundedSender<Message>, // geyser_loop
    broadcast_channel: SubscriberChannels,
    deshred_channel: broadcast::Sender<Message>,  // deshred_client_loop
    contact_info_channel: mpsc::UnboundedSender<ContactInfoNotification>,
    blocks_meta_tx: Option<mpsc::UnboundedSender<Message>>,
    dynamic_pre_accounts_program_ids: Arc<ArcSwap<HashSet<Pubkey>>>,
    pub shm_state: Arc<ArcSwap<ShmSubscriptionState>>,
    pub shm_path: Option<String>,
    pub publication: Option<Arc<crate::publication::PublicationProducer>>,
    owner_reject_registry: Arc<OwnerRejectRegistry>,
    plugin_cancellation_token: CancellationToken,
    plugin_task_tracker: TaskTracker,
    file_watcher: Arc<FileWatcher>,
    /// Stops and joins the bank thread once the runtime has shut down.
    bank_thread_handle: BankThreadHandle,
}

impl PluginInner {
    // Sends messages to the geyser_loop
    fn send_message(&self, message: Message) {
        self.broadcast_channel.observe_callback(message.get_slot());
        if self.grpc_channel.send(message).is_ok() {
            metrics::message_queue_size_inc();
        }
    }

    // Sends messages to the deshred subscribers if their filter allows it.
    fn send_deshred_message(&self, message: Message) {
        self.broadcast_channel.observe_callback(message.get_slot());
        if let Ok(count) = self.deshred_channel.send(message) {
            metrics::deshred_queue_size_inc(count as i64);
        }
    }

    // Sends messages to block meta storage
    fn send_blocks_meta_message(&self, message: Message) {
        if let Some(blocks_meta_tx) = &self.blocks_meta_tx {
            let _ = blocks_meta_tx.send(message);
        }
    }

    fn send_contact_info_message(&self, message: ContactInfoMessage, is_startup: bool) {
        let _ = self.contact_info_channel.send(ContactInfoNotification {
            message,
            is_startup,
        });
    }

    // Mirrors the subscribed accounts into the shared-memory region (startup and live updates).
    fn write_shm_account(&self, account: &ReplicaAccountInfoV3<'_>, slot: u64) {
        let shm_guard = self.shm_state.load();
        if let Some(ref writer) = shm_guard.writer {
            if let (Ok(pubkey_arr), Ok(owner_arr)) = (
                <&[u8; 32]>::try_from(account.pubkey),
                <&[u8; 32]>::try_from(account.owner),
            ) {
                if shm_guard.accounts.contains(pubkey_arr) {
                    if let Err(error) = writer.write_account(
                        pubkey_arr,
                        owner_arr,
                        account.lamports,
                        account.executable,
                        account.rent_epoch,
                        account.data,
                        slot,
                    ) {
                        log::warn!("shm write failed: {error}");
                    }
                }
            }
        }
    }
}

/// RAII startup guard that shuts down a newly started [`PublicationProducer`] (joining its
/// worker/IPC threads and unlinking its control socket) if any subsequent `on_load` step exits
/// early with `?` before [`PluginInner`] takes ownership (P1-10).
struct PublicationStartupGuard(Option<Arc<crate::publication::PublicationProducer>>);

impl PublicationStartupGuard {
    const fn new(producer: Option<Arc<crate::publication::PublicationProducer>>) -> Self {
        Self(producer)
    }

    const fn as_ref(&self) -> Option<&Arc<crate::publication::PublicationProducer>> {
        self.0.as_ref()
    }

    fn disarm(mut self) -> Option<Arc<crate::publication::PublicationProducer>> {
        self.0.take()
    }
}

impl Drop for PublicationStartupGuard {
    fn drop(&mut self) {
        if let Some(producer) = self.0.take() {
            producer.shutdown();
        }
    }
}

#[derive(Debug, Default)]
pub struct Plugin {
    inner: Option<PluginInner>,
}

impl Plugin {
    fn with_inner<F>(&self, f: F) -> PluginResult<()>
    where
        F: FnOnce(&PluginInner) -> PluginResult<()>,
    {
        let inner = self.inner.as_ref().expect("initialized");
        f(inner)
    }

    /// Returns the LS-B publication producer handle when `publication.enabled == true`.
    #[must_use]
    pub fn publication(&self) -> Option<Arc<crate::publication::PublicationProducer>> {
        self.inner
            .as_ref()
            .and_then(|inner| inner.publication.as_ref().map(Arc::clone))
    }

    /// Returns the legacy SHM v1 subscription state handle.
    #[must_use]
    pub fn shm_state(&self) -> Option<Arc<ArcSwap<ShmSubscriptionState>>> {
        self.inner
            .as_ref()
            .map(|inner| Arc::clone(&inner.shm_state))
    }
}

impl GeyserPlugin for Plugin {
    fn name(&self) -> &'static str {
        concat!(
            env!("CARGO_PKG_NAME"),
            "-",
            env!("CARGO_PKG_VERSION"),
            "+",
            env!("GIT_VERSION")
        )
    }

    /// Loads the configuration, then starts the runtime, the [`PrometheusService`] and the
    /// [`GrpcService`], and keeps the channels the callbacks feed.
    ///
    /// # Arguments
    ///
    /// * `config_file` - The path of the plugin's configuration file.
    /// * `is_reload` - Whether the validator is reloading the plugin. A reload takes no
    ///   snapshot.
    ///
    /// # Returns
    ///
    /// `Ok(())` once the services run.
    ///
    /// # Errors
    ///
    /// Fails if the configuration cannot be loaded, the runtime or the file watcher cannot be
    /// built, or the Prometheus or gRPC service fails to start. If a service fails to start, it
    /// cancels the services already started.
    ///
    /// # Panics
    ///
    /// Panics on a configuration that makes [`GrpcService::create`] panic.
    fn on_load(&mut self, config_file: &str, is_reload: bool) -> PluginResult<()> {
        let config = Config::load_from_file(config_file)?;
        let filter_limits = config.grpc.filter_limits.clone();
        let static_program_ids: HashSet<Pubkey> = config
            .grpc
            .pre_accounts_program_ids
            .iter()
            .map(|value| {
                Pubkey::from_str(value).map_err(|error| GeyserPluginError::ConfigFileReadError {
                    msg: format!(
                        "failed to parse grpc.pre_accounts_program_ids value {value:?}: {error}"
                    ),
                })
            })
            .collect::<PluginResult<HashSet<_>>>()?;
        let dynamic_pre_accounts_program_ids = Arc::new(ArcSwap::from_pointee(static_program_ids));
        let shm_path = config.shm.as_ref().map(|cfg| cfg.shm_path.clone());
        let shm_state = Arc::new(ArcSwap::from_pointee(ShmSubscriptionState::empty()));
        let publication =
            match config.publication.as_ref() {
                Some(pub_cfg) if pub_cfg.enabled => {
                    let reg_cfg = crate::publication::registry_config_from_plugin(pub_cfg)
                        .map_err(|error| GeyserPluginError::ConfigFileReadError {
                            msg: format!("invalid publication config: {error}"),
                        })?;
                    let producer = crate::publication::PublicationProducer::start(
                        reg_cfg,
                        Some(pub_cfg.control_socket.clone()),
                        crate::publication::ProducerTimingConfig {
                            diagnostic_timing: pub_cfg.diagnostic_timing,
                            ..crate::publication::ProducerTimingConfig::default()
                        },
                    )
                    .map_err(|error| {
                        GeyserPluginError::Custom(
                            format!("failed to start publication producer: {error}").into(),
                        )
                    })?;
                    Some(producer)
                }
                _ => None,
            };

        let publication_guard = PublicationStartupGuard::new(publication);

        // Setup logger
        solana_logger::setup_with_default(&config.log.level);

        log::info!("loading plugin: {}", self.name());

        // Reset metrics to prevent accumulation across plugin reload cycles
        metrics::reset_metrics();

        // Create inner
        let mut builder = Builder::new_multi_thread();
        if let Some(worker_threads) = config.tokio.worker_threads {
            builder.worker_threads(worker_threads);
        }
        if let Some(tokio_cpus) = config.tokio.affinity.clone() {
            builder.on_thread_start(move || {
                crate::util::cpu_core_affinity::set_thread_affinity(&tokio_cpus)
                    .expect("failed to set affinity")
            });
        }
        let plugin_cancellation_token = CancellationToken::new();
        let plugin_task_tracker = TaskTracker::new();
        let prometheus_cancellation_token = plugin_cancellation_token.child_token();
        let prometheus_task_tracker = plugin_task_tracker.clone();
        let grpc_cancellation_token = plugin_cancellation_token.child_token();
        let grpc_task_tracker = plugin_task_tracker.clone();

        let runtime = builder
            .thread_name_fn(crate::get_thread_name)
            .enable_all()
            .build()
            .map_err(|error| GeyserPluginError::Custom(Box::new(error)))?;

        let file_watcher = crate::file_watcher::FileWatcher::new().map_err(|error| {
            GeyserPluginError::Custom(format!("failed to create file watcher: {error:?}").into())
        })?;
        let file_watcher = Arc::new(file_watcher);
        let geyser_svc_file_watcher = Arc::clone(&file_watcher);
        let (grpc_channel_tx, grpc_channel_receiver) = mpsc::unbounded_channel();
        let dynamic_pre_accounts_for_grpc = Arc::clone(&dynamic_pre_accounts_program_ids);
        let shm_state_for_grpc = Arc::clone(&shm_state);
        let shm_path_for_grpc = shm_path.clone();
        let publication_for_grpc = publication_guard.as_ref().map(Arc::clone);
        let result = runtime.block_on(async move {
            static CRYPTO_PROVIDER_INIT: Once = Once::new();

            CRYPTO_PROVIDER_INIT.call_once(|| {
                let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            });
            // Create prometheus service First so if it fails the plugin doesn't spawn geyser tasks unnecessarily.
            PrometheusService::spawn(
                config.prometheus,
                prometheus_cancellation_token,
                prometheus_task_tracker,
                &VERSION,
            )
            .await
            .map_err(|error| GeyserPluginError::Custom(Box::new(error)))?;

            let grpc_channel_rx = BatchStreamUnboundedReceiver::new(grpc_channel_receiver);
            let grpc_service_result = GrpcService::create(
                config.grpc,
                is_reload,
                grpc_cancellation_token,
                grpc_task_tracker,
                geyser_svc_file_watcher,
                grpc_channel_rx,
                dynamic_pre_accounts_for_grpc,
                shm_state_for_grpc,
                shm_path_for_grpc,
                publication_for_grpc,
            )
            .await
            .map_err(|error| GeyserPluginError::Custom(format!("{error:?}").into()))?;
            Ok::<_, GeyserPluginError>(grpc_service_result)
        });

        let grpc_service_result = match result {
            Ok(val) => val,
            Err(e) => {
                log::error!("failed to start plugin services: {e}");
                plugin_cancellation_token.cancel();
                // join before returning because encoder already dropped, channel closed
                return Err(GeyserPluginError::Custom(format!("{e:?}").into()));
            }
        };

        self.inner = Some(PluginInner {
            #[cfg(test)]
            entry_test_pause: None,
            runtime,
            snapshot_channel: Mutex::new(grpc_service_result.snapshot_tx),
            snapshot_channel_closed: AtomicBool::new(false),
            filter_limits,
            grpc_channel: grpc_channel_tx,
            broadcast_channel: grpc_service_result.broadcast,
            deshred_channel: grpc_service_result.deshred_broadcast_tx,
            contact_info_channel: grpc_service_result.contact_info_tx,
            blocks_meta_tx: grpc_service_result.blocks_meta_tx,
            dynamic_pre_accounts_program_ids,
            shm_state,
            shm_path,
            publication: publication_guard.disarm(),
            owner_reject_registry: grpc_service_result.owner_reject_registry,
            plugin_cancellation_token,
            plugin_task_tracker,
            file_watcher,
            bank_thread_handle: grpc_service_result.bank_thread_handle,
        });

        Ok(())
    }

    /// Stops what `on_load` started, before the validator closes the library.
    ///
    /// It cancels the services, drops the file watcher and shuts the runtime down, waiting up to
    /// 30 s for its tasks to end.
    fn on_unload(&mut self) {
        if let Some(inner) = self.inner.take() {
            if let Some(ref publication) = inner.publication {
                publication.shutdown();
            }
            let number_of_tasks = inner.plugin_task_tracker.len();
            log::info!("shutting down plugin: {number_of_tasks} tasks to cancel.");
            inner.plugin_cancellation_token.cancel();
            inner.plugin_task_tracker.close();
            drop(inner.file_watcher);
            drop(inner.grpc_channel);
            // Closes the channel so `contact_info_loop` drains what is queued and exits.
            drop(inner.contact_info_channel);
            const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
            let now = std::time::Instant::now();
            log::info!(
                "waiting up to {:?} for plugin tasks to shut down",
                SHUTDOWN_TIMEOUT
            );
            inner.runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
            log::info!("tokio runtime shut down in {:?}", now.elapsed());
            // Off the runtime's workers, and bounded even if a task outlived the shutdown.
            inner.bank_thread_handle.stop_and_join();
            log::info!("plugin shutdown complete");
        }
    }

    fn update_account_from_snapshot(
        &self,
        account: ReplicaAccountInfoVersions,
        slot: u64,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            inner.broadcast_channel.observe_callback(slot);
            let account = match account {
                ReplicaAccountInfoVersions::V0_0_1(_info) => {
                    unreachable!("ReplicaAccountInfoVersions::V0_0_1 is not supported")
                }
                ReplicaAccountInfoVersions::V0_0_2(_info) => {
                    unreachable!("ReplicaAccountInfoVersions::V0_0_2 is not supported")
                }
                ReplicaAccountInfoVersions::V0_0_3(info) => info,
                ReplicaAccountInfoVersions::V0_0_4(_info) => {
                    unreachable!("ReplicaAccountInfoVersions::V0_0_4 is not supported")
                }
            };

            if let Ok(owner) = Pubkey::try_from(account.owner) {
                // Drop accounts from owners in the drop list, even during startup.
                if inner.filter_limits.accounts.owner_reject.contains(&owner) {
                    incr_geyser_event_dropped("account");
                    return Ok(());
                }
            }

            inner.write_shm_account(account, slot);

            if let Some(channel) = inner.snapshot_channel.lock().unwrap().as_ref() {
                let message = Message::Account(Arc::new(MessageAccount::from_geyser(
                    account, slot, true, None,
                )));
                match channel.send(Box::new(message)) {
                    Ok(()) => metrics::message_queue_size_inc(),
                    Err(_) => {
                        if !inner.snapshot_channel_closed.swap(true, Ordering::Relaxed) {
                            log::error!("failed to send message to startup queue: channel closed")
                        }
                    }
                }
            }

            Ok(())
        })
    }

    fn update_account_for_bank(
        &self,
        account: ReplicaAccountInfoVersions,
        slot: u64,
        bank_id: BankId,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            inner.broadcast_channel.observe_callback(slot);
            let account = match account {
                ReplicaAccountInfoVersions::V0_0_1(_info) => {
                    unreachable!("ReplicaAccountInfoVersions::V0_0_1 is not supported")
                }
                ReplicaAccountInfoVersions::V0_0_2(_info) => {
                    unreachable!("ReplicaAccountInfoVersions::V0_0_2 is not supported")
                }
                ReplicaAccountInfoVersions::V0_0_3(info) => info,
                ReplicaAccountInfoVersions::V0_0_4(_info) => {
                    unreachable!("ReplicaAccountInfoVersions::V0_0_4 is not supported")
                }
            };

            let mut history_ingress = inner.broadcast_channel.history.enter(
                slot,
                Some(bank_id),
                <[u8; 32]>::try_from(account.pubkey).ok(),
                false,
                false,
                true,
            );

            // LS-B independent account intake runs BEFORE legacy owner_reject filtering (§2.2.3).
            // Any LS failure invalidates LS fail-closed and NEVER alters or short-circuits legacy paths.
            if let Some(ref publication) = inner.publication {
                if let (Ok(key), Ok(owner)) = (
                    <[u8; 32]>::try_from(account.pubkey),
                    <[u8; 32]>::try_from(account.owner),
                ) {
                    if let Some(callback_mono_ns) = ls_callback_mono_ns(publication) {
                        let borrowed = crate::publication::BorrowedAccount {
                            slot,
                            bank_id,
                            key,
                            owner,
                            lamports: account.lamports,
                            executable: account.executable,
                            rent_epoch: account.rent_epoch,
                            data: account.data,
                            write_version: account.write_version,
                            signature: account.txn.map(|tx| *tx.signature().as_array()),
                            callback_mono_ns,
                        };
                        match publication.admit_account(borrowed) {
                            Ok(ingress) => {
                                if let Some(seq) = ingress.ingress_seq() {
                                    match crate::publication::OwnedAccount::from_borrowed(
                                        borrowed, seq,
                                    ) {
                                        Ok(owned) => {
                                            if let Err(err) = ingress.commit(owned) {
                                                publication.report_callback_error(
                                                    crate::publication::revocation_log::CallbackErrorKind::Account,
                                                    &err,
                                                    callback_mono_ns,
                                                );
                                            }
                                        }
                                        Err(err) => {
                                            drop(ingress);
                                            publication.report_callback_error(
                                                crate::publication::revocation_log::CallbackErrorKind::Account,
                                                &err,
                                                callback_mono_ns,
                                            );
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                publication.report_callback_error(
                                    crate::publication::revocation_log::CallbackErrorKind::Account,
                                    &err,
                                    callback_mono_ns,
                                );
                            }
                        }
                    }
                }
            }

            if let Ok(owner) = Pubkey::try_from(account.owner) {
                // Only explicitly registered live accounts can bypass the owner drop.
                if inner.filter_limits.accounts.owner_reject.contains(&owner) {
                    let pubkey = Pubkey::try_from(account.pubkey)
                        .map_err(|error| GeyserPluginError::Custom(Box::new(error)))?;
                    if inner.owner_reject_registry.allows(&pubkey, slot) {
                        // Exempt updates are gRPC-only; never mirror them to SHM.
                        let mut message =
                            MessageAccount::from_geyser(account, slot, false, Some(bank_id));
                        message.owner_reject_exempt = true;
                        let message = Arc::new(message);
                        history_ingress.attach(&message);
                        inner.send_message(Message::Account(message));
                    } else {
                        incr_geyser_event_dropped("account");
                    }
                    return Ok(());
                }
            }

            inner.write_shm_account(account, slot);

            let message = Message::Account(Arc::new(MessageAccount::from_geyser(
                account,
                slot,
                false,
                Some(bank_id),
            )));
            if let Message::Account(account) = &message {
                history_ingress.attach(account);
            }
            inner.send_message(message);
            Ok(())
        })
    }

    fn notify_end_of_startup(&self) -> PluginResult<()> {
        self.with_inner(|inner| {
            let _snapshot_channel = inner.snapshot_channel.lock().unwrap().take();
            Ok(())
        })
    }

    /// Called when a bank-scoped slot status is updated.
    ///
    /// `bank_id` identifies the concrete bank instance associated with this
    /// status update. This method is called for statuses tied to a particular
    /// `Bank`: `Confirmed`, `Processed`, `Rooted`, and `CreatedBank`.
    #[allow(unused_variables)]
    fn update_bank_status(
        &self,
        slot: Slot,
        parent: Option<u64>,
        status: &SlotStatus,
        bank_id: BankId,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            inner.broadcast_channel.history.observe_callback(slot);
            let _history_ingress = inner.broadcast_channel.history.enter(
                slot,
                Some(bank_id),
                None,
                matches!(status, SlotStatus::Dead(_)),
                matches!(status, SlotStatus::Confirmed | SlotStatus::Rooted),
                false,
            );
            if matches!(status, SlotStatus::Rooted) {
                inner
                    .broadcast_channel
                    .history
                    .rooted(slot, parent, bank_id);
            }
            // In v18, `SlotStatus::Dead(_)` is delivered via `update_bank_status` rather than
            // `update_slot_status`. Route Dead conservatively to `on_dead_slot(slot)` (§2.2.5)
            // and bank-scoped statuses to their exact handlers.
            if let Some(ref publication) = inner.publication {
                if matches!(status, SlotStatus::Dead(_)) {
                    if let Err(err) = publication.on_dead_slot(slot) {
                        let mono_ns = crate::publication::ingress::now_mono_ns().unwrap_or(0);
                        publication.report_callback_error(
                            crate::publication::revocation_log::CallbackErrorKind::DeadSlot,
                            &err,
                            mono_ns,
                        );
                    }
                } else if let Some(mono_ns) = ls_callback_mono_ns(publication) {
                    let ls_res = match status {
                        SlotStatus::CreatedBank => {
                            publication.on_created_bank(slot, bank_id, parent, mono_ns)
                        }
                        SlotStatus::Processed => {
                            publication.on_processed(slot, bank_id, parent, mono_ns)
                        }
                        SlotStatus::Confirmed => {
                            publication.on_confirmed(slot, bank_id, parent, mono_ns)
                        }
                        SlotStatus::Rooted => publication.on_rooted(slot, bank_id, parent, mono_ns),
                        _ => Ok(()),
                    };
                    if let Err(err) = ls_res {
                        publication.report_callback_error(
                            crate::publication::revocation_log::CallbackErrorKind::BankStatus,
                            &err,
                            mono_ns,
                        );
                    }
                }
            }
            if matches!(status, SlotStatus::Processed) {
                let shm_guard = inner.shm_state.load();
                if let Some(ref writer) = shm_guard.writer {
                    writer.update_global_slot(slot);
                }
            }

            let message = Message::Slot(Arc::new(MessageSlot::from_geyser(
                slot,
                parent,
                status,
                Some(bank_id),
            )));

            match status {
                SlotStatus::Processed | SlotStatus::Confirmed | SlotStatus::Rooted => {
                    // Processed/Confirmed/Finalized slot status updates are delivered by the block reconstruction loop once their bank seals.
                    // They still go through geyser_loop, which hands them to block reconstruction without broadcasting them,
                    // so they keep their order with the bank data, CreatedBank and Dead sent before them.
                    //
                    // They used to go straight to block reconstruction and could overtake everything still queued in geyser_loop:
                    //
                    // 1. A Dead for an older bank discarded the new bank whose status overtook it.
                    //    Block reconstruction discards every bank registered for the Dead's slot.
                    //
                    //    slot 9 ◄── slot 10
                    //               ├── b1   replay fails → Dead(10)
                    //               └── b2   repaired replacement, must be delivered
                    //
                    //    agave sends:    CreatedBank(b1) ─► Dead(10) ─► seal(b2) ─► Processed(b2)
                    //                                                                    │
                    //                           ┌────────────────────────────────────────┘
                    //                           │ direct channel, skips geyser_loop
                    //                           ▼
                    //    storage gets:   CreatedBank(b1) ─► Processed(b2) ─► Dead(10) ─► seal(b2)
                    //
                    //    Processed(b2)   slot_to_banks[10] = [b1, b2]
                    //    Dead(10)        discards every bank of slot 10: b1 and b2   ✘
                    //    seal(b2)        b2 is discarded, so its data is dropped
                    //    result          slot 10 is never delivered
                    //
                    // 2. A loser whose data arrived after its winner's Confirmed was replayed as confirmed.
                    //    Losers are only discarded among the banks already registered when the slot resolves.
                    //
                    //    slot 9 ◄── slot 10
                    //               ├── b1   froze, then dumped as a duplicate (loser)
                    //               └── b2   repaired, Confirmed (winner)
                    //
                    //    agave sends:    seal(b1) ─► seal(b2) ─► Confirmed(b2)
                    //                                                 │
                    //                   ┌─────────────────────────────┘
                    //                   │ direct channel, skips geyser_loop
                    //                   ▼
                    //    storage gets:   Confirmed(b2) ─► seal(b1) ─► seal(b2)
                    //
                    //    Confirmed(b2)   resolved[10] = b2, discards the other banks of slot 10: none yet
                    //    seal(b1)        b1 is not discarded, so it is added to replayed_slot[10]   ✘
                    //    seal(b2)        replayed_slot[10] = [b1, b2]
                    //    result          a Confirmed replay of slot 10 serves b1 and b2
                    //
                    // 3. A child's commitment never reached its parent when the status arrived before the data.
                    //    Passing a commitment up needs the child's parent slot, which is only known once its data arrives.
                    //
                    //    slot 9 ◄── slot 10 (b2) ◄── slot 11 (b3)
                    //               no own Confirmed  Confirmed
                    //
                    //    agave sends:    seal(b2) ─► seal(b3) ─► Confirmed(b3)
                    //                                                 │
                    //                   ┌─────────────────────────────┘
                    //                   │ direct channel, skips geyser_loop
                    //                   ▼
                    //    storage gets:   Confirmed(b3) ─► seal(b2) ─► seal(b3)
                    //
                    //    Confirmed(b3)   slot 11 floor = Confirmed; b3 has no buffer, so its parent is unknown
                    //                    → slot 10 is not raised, and the floor is marked as already raised
                    //    seal(b2)        slot 10 has no floor → nothing
                    //    seal(b3)        emits slot 11 Processed + Confirmed, but never walks up to slot 10   ✘
                    //    result          slot 10 is never delivered at Confirmed
                    inner.send_message(message.clone());
                }
                SlotStatus::Dead(_) => {
                    // geyser_loop sends it at processed. Block reconstruction discards the slot's
                    // banks and sends it at confirmed and finalized, as it lands.
                    inner.send_message(message.clone());
                }
                variant @ (SlotStatus::FirstShredReceived | SlotStatus::Completed) => {
                    unreachable!(
                        "variant {:?} is expected to be emitted from `update_slot_status`",
                        variant
                    )
                }
                SlotStatus::CreatedBank => {
                    // geyser_loop broadcasts it at processed, and block reconstruction needs it to
                    // seal the bank. At confirmed and finalized, block reconstruction sends it with
                    // the bank's content when the bank reaches that level, so it is not broadcast
                    // there now.
                    inner.send_message(message.clone());
                }
            }

            // Deshred subscribers need to receive all slot status updates.
            inner.send_deshred_message(message.clone());

            // Blocks meta subscribers need to receive all slot status updates.
            inner.send_blocks_meta_message(message);

            metrics::update_slot_status(status, slot);
            Ok(())
        })
    }

    /// Hands a slot status that names no bank to geyser_loop, the deshred subscribers and the
    /// block meta storage.
    ///
    /// geyser_loop sends it at processed, and block reconstruction at confirmed and finalized.
    ///
    /// # Arguments
    ///
    /// * `slot` - The slot.
    /// * `parent` - The slot's parent, if the validator knows it.
    /// * `status` - [`SlotStatus::FirstShredReceived`] or [`SlotStatus::Completed`].
    ///
    /// # Returns
    ///
    /// Always `Ok(())`.
    ///
    /// # Panics
    ///
    /// Panics if the plugin is not loaded, or if `status` is one that
    /// [`GeyserPlugin::update_bank_status`] reports: [`SlotStatus::Processed`],
    /// [`SlotStatus::Confirmed`], [`SlotStatus::Rooted`], [`SlotStatus::CreatedBank`] or
    /// [`SlotStatus::Dead`].
    fn update_slot_status(
        &self,
        slot: u64,
        parent: Option<u64>,
        status: &SlotStatus,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            inner.broadcast_channel.history.observe_callback(slot);
            let _history_ingress = inner.broadcast_channel.history.enter(
                slot,
                None,
                None,
                matches!(status, SlotStatus::Dead(_)),
                false,
                false,
            );
            if let Some(ref publication) = inner.publication {
                if matches!(status, SlotStatus::Dead(_)) {
                    if let Err(err) = publication.on_dead_slot(slot) {
                        let mono_ns = crate::publication::ingress::now_mono_ns().unwrap_or(0);
                        publication.report_callback_error(
                            crate::publication::revocation_log::CallbackErrorKind::DeadSlot,
                            &err,
                            mono_ns,
                        );
                    }
                } else {
                    publication.observe_callback(slot);
                }
            }
            #[cfg(test)]
            if let Some((entered, resume)) = &inner.entry_test_pause {
                entered.wait();
                resume.wait();
            }
            if matches!(status, SlotStatus::Processed) {
                let shm_guard = inner.shm_state.load();
                if let Some(ref writer) = shm_guard.writer {
                    writer.update_global_slot(slot);
                }
            }

            let message = Message::Slot(Arc::new(MessageSlot::from_geyser(
                slot, parent, status, None,
            )));
            inner.send_message(message.clone());

            match status {
                SlotStatus::FirstShredReceived | SlotStatus::Completed => {}
                variant @ (SlotStatus::Processed
                | SlotStatus::Confirmed
                | SlotStatus::Rooted
                | SlotStatus::CreatedBank
                | SlotStatus::Dead(_)) => {
                    unreachable!(
                        "variant {:?} expected to be emitted from `update_bank_status`",
                        variant
                    );
                }
            }

            // Deshred subscribers need to receive all slot status updates.
            inner.send_deshred_message(message.clone());

            // Blocks meta subscribers need to receive all slot status updates.
            inner.send_blocks_meta_message(message);

            metrics::update_slot_status(status, slot);
            Ok(())
        })
    }

    fn notify_transaction_for_bank(
        &self,
        transaction: ReplicaTransactionInfoVersions,
        slot: solana_clock::Slot,
        bank_id: BankId,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            inner.broadcast_channel.history.observe_callback(slot);
            let _history_ingress = inner.broadcast_channel.history.enter(
                slot,
                Some(bank_id),
                None,
                false,
                false,
                true,
            );
            let transaction = match transaction {
                ReplicaTransactionInfoVersions::V0_0_4(info) => info,
                ReplicaTransactionInfoVersions::V0_0_5(info) => {
                    if let Some(ref publication) = inner.publication {
                        if let Some(mono_ns) = ls_callback_mono_ns(publication) {
                            if let Err(err) = publication.on_transaction(
                                slot,
                                bank_id,
                                info.index as u64,
                                *info.signature.as_array(),
                                info.is_vote,
                                info.transaction_status_meta.status.is_err(),
                                mono_ns,
                            ) {
                                publication.report_callback_error(
                                    crate::publication::revocation_log::CallbackErrorKind::Transaction,
                                    &err,
                                    mono_ns,
                                );
                            }
                        }
                    }
                    let message = Message::Transaction(Arc::new(
                        MessageTransaction::from_geyser_v5(info, slot, bank_id),
                    ));
                    inner.send_message(message);
                    return Ok(());
                }
            };

            if let Some(ref publication) = inner.publication {
                if let Some(mono_ns) = ls_callback_mono_ns(publication) {
                    if let Err(err) = publication.on_transaction(
                        slot,
                        bank_id,
                        transaction.index as u64,
                        *transaction.signature.as_array(),
                        transaction.is_vote,
                        transaction.transaction_status_meta.status.is_err(),
                        mono_ns,
                    ) {
                        publication.report_callback_error(
                            crate::publication::revocation_log::CallbackErrorKind::Transaction,
                            &err,
                            mono_ns,
                        );
                    }
                }
            }

            let message = Message::Transaction(Arc::new(MessageTransaction::from_geyser(
                transaction,
                slot,
                bank_id,
            )));
            inner.send_message(message);

            Ok(())
        })
    }

    fn pre_accounts_program_ids(&self) -> Vec<Pubkey> {
        self.inner
            .as_ref()
            .map(|inner| {
                inner
                    .dynamic_pre_accounts_program_ids
                    .load()
                    .iter()
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn pre_accounts_program_ids_shared(&self) -> Option<Arc<ArcSwap<HashSet<Pubkey>>>> {
        self.inner
            .as_ref()
            .map(|inner| Arc::clone(&inner.dynamic_pre_accounts_program_ids))
    }

    fn notify_entry_update_parent(
        &self,
        update_parent: ReplicaEntryUpdateParentInfoVersions,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            let ReplicaEntryUpdateParentInfoVersions::V0_0_1(info) = update_parent;
            if let Some(ref publication) = inner.publication {
                if let Err(err) = publication.on_cleared_bank(info.slot, info.cleared_bank_id) {
                    let mono_ns = crate::publication::ingress::now_mono_ns().unwrap_or(0);
                    publication.report_callback_error(
                        crate::publication::revocation_log::CallbackErrorKind::ClearedBank,
                        &err,
                        mono_ns,
                    );
                }
            }
            let message =
                Message::EntryUpdateParent(Arc::new(MessageEntryUpdateParent::from_geyser(info)));
            inner.send_message(message);
            Ok(())
        })
    }

    fn notify_deshred_update_parent(
        &self,
        update_parent: ReplicaDeshredUpdateParentInfoVersions,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            let ReplicaDeshredUpdateParentInfoVersions::V0_0_1(info) = update_parent;
            let message = Message::DeshredUpdateParent(Arc::new(
                MessageDeshredUpdateParent::from_geyser(info),
            ));
            inner.send_deshred_message(message);
            Ok(())
        })
    }

    fn notify_entry_for_bank(
        &self,
        entry: ReplicaEntryInfoVersions,
        bank_id: BankId,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            #[allow(clippy::infallible_destructuring_match)]
            let entry = match entry {
                ReplicaEntryInfoVersions::V0_0_1(_entry) => {
                    unreachable!("ReplicaEntryInfoVersions::V0_0_1 is not supported")
                }
                ReplicaEntryInfoVersions::V0_0_2(entry) => entry,
            };

            inner.broadcast_channel.history.observe_callback(entry.slot);
            let _history_ingress = inner.broadcast_channel.history.enter(
                entry.slot,
                Some(bank_id),
                None,
                false,
                false,
                true,
            );
            if let Some(ref publication) = inner.publication {
                if let Ok(hash_arr) = <[u8; 32]>::try_from(entry.hash) {
                    if let Some(mono_ns) = ls_callback_mono_ns(publication) {
                        if let Err(err) = publication.on_entry(
                            entry.slot,
                            bank_id,
                            entry.index as u64,
                            entry.starting_transaction_index as u64,
                            entry.executed_transaction_count,
                            entry.num_hashes,
                            hash_arr,
                            mono_ns,
                        ) {
                            publication.report_callback_error(
                                crate::publication::revocation_log::CallbackErrorKind::Entry,
                                &err,
                                mono_ns,
                            );
                        }
                    }
                }
            }

            let message = Message::Entry(Arc::new(MessageEntry::from_geyser(entry, bank_id)));
            inner.send_message(message);

            Ok(())
        })
    }

    fn notify_block_metadata_for_bank(
        &self,
        blockinfo: ReplicaBlockInfoVersions,
        bank_id: BankId,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            #[allow(clippy::infallible_destructuring_match)]
            let blockinfo = match blockinfo {
                ReplicaBlockInfoVersions::V0_0_5(info) => info,
            };

            inner
                .broadcast_channel
                .history
                .observe_callback(blockinfo.slot);
            let _history_ingress = inner.broadcast_channel.history.enter(
                blockinfo.slot,
                Some(bank_id),
                None,
                false,
                false,
                true,
            );
            if let Some(ref publication) = inner.publication {
                if let (Ok(last_bh), Ok(parent_bh)) = (
                    crate::publication::decode_blockhash_bs58(blockinfo.blockhash),
                    crate::publication::decode_blockhash_bs58(blockinfo.parent_blockhash),
                ) {
                    if let Some(mono_ns) = ls_callback_mono_ns(publication) {
                        if let Err(err) = publication.close_accounts(crate::publication::BankMeta {
                            slot: blockinfo.slot,
                            bank_id,
                            parent_slot: blockinfo.parent_slot,
                            last_blockhash: last_bh,
                            parent_last_blockhash: parent_bh,
                            executed_transaction_count: blockinfo.executed_transaction_count,
                            entries_count: blockinfo.entry_count,
                            callback_mono_ns: mono_ns,
                        }) {
                            publication.report_callback_error(
                                crate::publication::revocation_log::CallbackErrorKind::BlockMeta,
                                &err,
                                mono_ns,
                            );
                        }
                    }
                }
            }

            let message =
                Message::BlockMeta(Arc::new(MessageBlockMeta::from_geyser(blockinfo, bank_id)));

            // It's super important that block-meta message goes to the geyser loop message channel,
            // and not straight to block-reconstruction.
            // The reason why is during block freeze, in agave, some account update are emitted really late, but before block-meta.
            // In order to guarantee those account update are seen by the block-reconstruction state machine and all downstream customer,
            // we must send the block-meta message to the geyser loop, so that it be emitted to the block-reconstruction loop after all account update messages have been processed.
            inner.send_message(message.clone());
            inner.send_blocks_meta_message(message);

            Ok(())
        })
    }

    fn notify_deshred_transaction(
        &self,
        transaction: ReplicaDeshredTransactionInfoVersions,
        slot: u64,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            let message = Message::DeshredTransaction(Arc::new(
                MessageDeshredTransaction::from_geyser_versioned(transaction, slot),
            ));
            inner.send_deshred_message(message);

            Ok(())
        })
    }

    fn notify_block_footer(
        &self,
        block_footer: ReplicaBlockFooterInfoVersions,
        bank_id: BankId,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            #[allow(clippy::infallible_destructuring_match)]
            let info = match block_footer {
                ReplicaBlockFooterInfoVersions::V0_0_2(info) => info,
            };

            inner.broadcast_channel.history.observe_callback(info.slot);
            let _history_ingress = inner.broadcast_channel.history.enter(
                info.slot,
                Some(bank_id),
                None,
                false,
                false,
                true,
            );

            let message =
                Message::BlockFooter(Arc::new(MessageBlockFooter::from_geyser(info, bank_id)));
            if let Some(ref publication) = inner.publication {
                if let Message::BlockFooter(ref footer) = message {
                    if let Some(mono_ns) = ls_callback_mono_ns(publication) {
                        let digest =
                            crate::publication::hash_block_footer_proto(&footer.block_footer);
                        if let Err(err) =
                            publication.on_block_footer(info.slot, bank_id, digest, mono_ns)
                        {
                            publication.report_callback_error(
                                crate::publication::revocation_log::CallbackErrorKind::BlockFooter,
                                &err,
                                mono_ns,
                            );
                        }
                    }
                }
            }
            inner.send_message(message);

            Ok(())
        })
    }

    fn notify_contact_info(
        &self,
        info: ReplicaContactInfoVersions,
        is_startup: bool,
    ) -> PluginResult<()> {
        self.with_inner(|inner| {
            #[allow(clippy::infallible_destructuring_match)]
            let info = match info {
                ReplicaContactInfoVersions::V0_0_1(info) => info,
            };
            let message = ContactInfoMessage::Node(Arc::new(MessageContactInfo::from_geyser(info)));
            inner.send_contact_info_message(message, is_startup);
            Ok(())
        })
    }

    fn notify_contact_info_removed(&self, pubkey: &[u8]) -> PluginResult<()> {
        self.with_inner(|inner| {
            let message = ContactInfoMessage::Removed(Arc::new(
                MessageContactInfoRemoved::from_geyser(pubkey),
            ));
            // Removals only occur once the startup replay is done.
            inner.send_contact_info_message(message, false);
            Ok(())
        })
    }

    fn contact_info_notifications_enabled(&self) -> bool {
        true
    }

    fn account_data_notifications_enabled(&self) -> bool {
        true
    }

    fn account_data_snapshot_notifications_enabled(&self) -> bool {
        false
    }

    fn transaction_notifications_enabled(&self) -> bool {
        true
    }

    fn entry_notifications_enabled(&self) -> bool {
        true
    }

    fn deshred_transaction_notifications_enabled(&self) -> bool {
        true
    }

    fn deshred_transaction_alt_resolution_enabled(&self) -> bool {
        true
    }

    fn block_footer_notifications_enabled(&self) -> bool {
        true
    }
}

fn ls_callback_mono_ns(publication: &crate::publication::PublicationProducer) -> Option<u64> {
    match crate::publication::ingress::now_mono_ns() {
        Ok(ts) => Some(ts),
        Err(err) => {
            let _ = publication.invalidate_with_cause(
                solana_shm_accounts::publication::Invalidation::SourceUnhealthy,
                "callback_monotonic_clock_read",
            );
            publication.report_callback_error(
                crate::publication::revocation_log::CallbackErrorKind::Clock,
                &err,
                0,
            );
            None
        }
    }
}

#[no_mangle]
#[allow(improper_ctypes_definitions)]
/// # Safety
///
/// This function returns the Plugin pointer as trait GeyserPlugin.
pub unsafe extern "C" fn _create_plugin() -> *mut dyn GeyserPlugin {
    let plugin = Plugin::default();
    let plugin: Box<dyn GeyserPlugin> = Box::new(plugin);
    Box::into_raw(plugin)
}

#[cfg(test)]
impl Plugin {
    pub(crate) fn test_for_order_routing(
        grpc_channel: mpsc::UnboundedSender<Message>,
        broadcast_channel: SubscriberChannels,
    ) -> Self {
        let (contact_tx, _contact_rx) = mpsc::unbounded_channel();
        let (_bank_thread, bank_thread_handle) =
            crate::bank_thread::BankThread::spawn().expect("local bank thread");
        Self {
            inner: Some(PluginInner {
                entry_test_pause: None,
                runtime: Builder::new_current_thread()
                    .build()
                    .expect("local test runtime"),
                snapshot_channel: Mutex::new(None),
                snapshot_channel_closed: AtomicBool::new(false),
                filter_limits: FilterLimits::default(),
                grpc_channel,
                deshred_channel: broadcast::channel(4).0,
                contact_info_channel: contact_tx,
                broadcast_channel,
                blocks_meta_tx: None,
                dynamic_pre_accounts_program_ids: Arc::new(ArcSwap::from_pointee(HashSet::new())),
                shm_state: Arc::new(ArcSwap::from_pointee(ShmSubscriptionState::empty())),
                shm_path: None,
                publication: None,
                owner_reject_registry: Arc::new(OwnerRejectRegistry::default()),
                plugin_cancellation_token: CancellationToken::new(),
                plugin_task_tracker: TaskTracker::new(),
                file_watcher: Arc::new(
                    FileWatcher::new().expect("local watcher without file registrations"),
                ),
                bank_thread_handle,
            }),
        }
    }

    pub(crate) fn test_send_data(&self, message: Message) {
        let inner = self.inner.as_ref().expect("plugin loaded");
        inner.send_message(message);
    }

    pub(crate) fn test_shutdown(self) {
        if let Some(inner) = self.inner {
            inner.bank_thread_handle.stop_and_join();
            inner.runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tracked_account_history_v1 {
    use super::*;
    use crate::bank_thread::BankThread;
    use std::{collections::HashMap, sync::Barrier};
    use yellowstone_grpc_proto::prelude::*;
    fn order_ack_observation(watermark: u64) -> (Option<u64>, Option<u64>) {
        let key = Pubkey::new_from_array([1; 32]);
        let mut order = SubscribeRequestOrderWrites {
            protocol_version: Some(1),
            request_version: Some(1),
            tracked_keys: vec![key.to_bytes().to_vec()],
            ..Default::default()
        };
        order.request_sha256 = crate::order_protocol::request_digest(&order);
        let request = SubscribeRequest {
            commitment: Some(1),
            order_writes: Some(order),
            accounts: HashMap::from([(
                "a".into(),
                SubscribeRequestFilterAccounts {
                    account: vec![key.to_string()],
                    include_owner_rejected: Some(true),
                    ..Default::default()
                },
            )]),
            slots: HashMap::from([(
                "s".into(),
                SubscribeRequestFilterSlots {
                    interslot_updates: Some(true),
                    ..Default::default()
                },
            )]),
            blocks_meta: HashMap::from([("m".into(), SubscribeRequestFilterBlocksMeta {})]),
            ..Default::default()
        };
        let owner =
            crate::order_protocol::control(subscribe_update::UpdateOneof::OwnerRejectExemption(
                SubscribeUpdateOwnerRejectExemption {
                    accounts: vec![OwnerRejectExemptAccount {
                        pubkey: key.to_string(),
                        active_from_slot: 99,
                    }],
                    owner_reject: vec![],
                },
            ));
        let mut updates = Vec::new();
        crate::order_stream::OrderSession::default()
            .request(&request, &owner, watermark, &mut |u| {
                updates.push(u);
                Ok(())
            })
            .expect("legacy order registration");
        let Some(subscribe_update::UpdateOneof::OrderCoverageAck(ack)) = updates
            .pop()
            .expect("legacy ack")
            .as_subscribe_update()
            .update_oneof
        else {
            panic!("expected order ack")
        };
        (
            ack.observed_callback_slot_high_watermark,
            ack.active_from_slot,
        )
    }
    #[test]
    fn r2_entry_legacy_ack_observation_matches_baseline_before_message_publish() {
        let channels = SubscriberChannels::new(4, 4, 4);
        channels.observe_callback(99);
        let (grpc_tx, mut grpc_rx) = mpsc::unbounded_channel();
        let (contact_tx, _contact_rx) = mpsc::unbounded_channel();
        let entered = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        let (_bank_thread, bank_thread_handle) = BankThread::spawn().expect("local bank thread");
        let plugin = Plugin {
            inner: Some(PluginInner {
                entry_test_pause: Some((Arc::clone(&entered), Arc::clone(&resume))),
                runtime: Builder::new_current_thread()
                    .build()
                    .expect("local test runtime"),
                snapshot_channel: Mutex::new(None),
                snapshot_channel_closed: AtomicBool::new(false),
                filter_limits: FilterLimits::default(),
                grpc_channel: grpc_tx,
                deshred_channel: broadcast::channel(4).0,
                contact_info_channel: contact_tx,
                broadcast_channel: channels.clone(),
                blocks_meta_tx: None,
                dynamic_pre_accounts_program_ids: Arc::new(ArcSwap::from_pointee(HashSet::new())),
                shm_state: Arc::new(ArcSwap::from_pointee(ShmSubscriptionState::empty())),
                shm_path: None,
                publication: None,
                owner_reject_registry: Arc::new(OwnerRejectRegistry::default()),
                plugin_cancellation_token: CancellationToken::new(),
                plugin_task_tracker: TaskTracker::new(),
                file_watcher: Arc::new(
                    FileWatcher::new().expect("local watcher without file registrations"),
                ),
                bank_thread_handle,
            }),
        };
        let observed = std::thread::scope(|scope| {
            let callback = scope.spawn(|| {
                plugin.update_slot_status(100, Some(99), &super::SlotStatus::FirstShredReceived)
            });
            entered.wait();
            assert!(!channels.history.enabled());
            let observed =
                order_ack_observation(channels.callback_watermark.load(Ordering::SeqCst));
            let (watch, plan) = channels
                .history
                .register(
                    vec![OrderKeyCoverage {
                        pubkey: vec![1; 32],
                        active_from_slot: None,
                        owner_exempt_active_from_slot: Some(0),
                    }],
                    0,
                )
                .expect("history barrier uses independent entry watermark");
            let switch = plan.switch;
            drop((watch, plan));
            resume.wait();
            assert_eq!(
                switch, 101,
                "already entered slot100 cannot become a promised half Bank"
            );
            callback
                .join()
                .expect("entry callback")
                .expect("slot callback success");
            observed
        });
        assert_eq!(
            observed,
            order_ack_observation(99),
            "baseline only observes slot100 inside send_message"
        );
        assert_eq!(channels.callback_watermark.load(Ordering::SeqCst), 100);
        assert!(grpc_rx.try_recv().is_ok());
        if let Some(inner) = plugin.inner {
            inner.bank_thread_handle.stop_and_join();
        }
    }

    #[rstest::rstest]
    #[case::deshred_transaction(true)]
    #[case::deshred_update_parent(false)]
    fn deshred_advances_watermark_and_history_cutover_as_live(#[case] send_deshred_tx: bool) {
        use {
            agave_geyser_plugin_interface::geyser_plugin_interface::{
                ReplicaDeshredTransactionInfoV2, ReplicaDeshredUpdateParentInfo,
            },
            solana_hash::Hash,
            solana_message::Message as SolMessage,
            solana_signature::Signature,
            solana_transaction::{versioned::VersionedTransaction, Transaction},
        };

        let channels = SubscriberChannels::new(4, 4, 4);
        channels.observe_callback(99);
        let (grpc_tx, _grpc_rx) = mpsc::unbounded_channel();
        let (deshred_tx, mut deshred_rx) = broadcast::channel(4);
        let (contact_tx, _contact_rx) = mpsc::unbounded_channel();
        let (_bank_thread, bank_thread_handle) = BankThread::spawn().expect("local bank thread");
        let plugin = Plugin {
            inner: Some(PluginInner {
                entry_test_pause: None,
                runtime: Builder::new_current_thread()
                    .build()
                    .expect("local test runtime"),
                snapshot_channel: Mutex::new(None),
                snapshot_channel_closed: AtomicBool::new(false),
                filter_limits: FilterLimits::default(),
                grpc_channel: grpc_tx,
                deshred_channel: deshred_tx,
                contact_info_channel: contact_tx,
                broadcast_channel: channels.clone(),
                blocks_meta_tx: None,
                dynamic_pre_accounts_program_ids: Arc::new(ArcSwap::from_pointee(HashSet::new())),
                shm_state: Arc::new(ArcSwap::from_pointee(ShmSubscriptionState::empty())),
                shm_path: None,
                publication: None,
                owner_reject_registry: Arc::new(OwnerRejectRegistry::default()),
                plugin_cancellation_token: CancellationToken::new(),
                plugin_task_tracker: TaskTracker::new(),
                file_watcher: Arc::new(
                    FileWatcher::new().expect("local watcher without file registrations"),
                ),
                bank_thread_handle,
            }),
        };

        let slot = 100;
        if send_deshred_tx {
            let signature = Signature::from([7u8; 64]);
            let payer = Pubkey::new_unique();
            let mut tx = Transaction::new_unsigned(SolMessage::new(&[], Some(&payer)));
            tx.signatures = vec![signature];
            let versioned = VersionedTransaction::from(tx);
            let info = ReplicaDeshredTransactionInfoV2 {
                signature: &signature,
                is_vote: false,
                transaction: &versioned,
                loaded_addresses: None,
                completed_data_set_starting_shred_index: 0,
                completed_data_set_ending_shred_index_exclusive: 1,
            };
            plugin
                .notify_deshred_transaction(
                    ReplicaDeshredTransactionInfoVersions::V0_0_2(&info),
                    slot,
                )
                .expect("deshred transaction callback succeeds");
        } else {
            let parent_block_id = Hash::default();
            let info = ReplicaDeshredUpdateParentInfo {
                slot,
                update_parent_fec_set_index: 0,
                parent_slot: 99,
                parent_block_id: &parent_block_id,
            };
            plugin
                .notify_deshred_update_parent(
                    ReplicaDeshredUpdateParentInfoVersions::V0_0_1(&info),
                )
                .expect("deshred update_parent callback succeeds");
        }

        // Restored live 5d10ffe4e94c27088ddcf4738e87fe1fdf464a7e (`plugin/entry.rs:82-84`):
        // deshred delivery observes `message.get_slot()` so callback_watermark advances to 100
        // and the initial history cutover switch advances to 101.
        assert!(
            deshred_rx.try_recv().is_ok(),
            "deshred message must be delivered on deshred_channel"
        );
        assert_eq!(
            channels.callback_watermark.load(Ordering::SeqCst),
            slot,
            "deshred message for slot {slot} must advance callback_watermark to {slot}"
        );
        assert_eq!(
            order_ack_observation(channels.callback_watermark.load(Ordering::SeqCst)),
            order_ack_observation(slot)
        );
        let (watch, plan) = channels
            .history
            .register(
                vec![OrderKeyCoverage {
                    pubkey: vec![1; 32],
                    active_from_slot: None,
                    owner_exempt_active_from_slot: Some(0),
                }],
                0,
            )
            .expect("history register after deshred callback");
        assert_eq!(
            plan.switch,
            slot + 1,
            "deshred for slot {slot} must advance initial history switch to 101"
        );
        drop((watch, plan));

        if let Some(inner) = plugin.inner {
            inner.bank_thread_handle.stop_and_join();
        }
    }
}
