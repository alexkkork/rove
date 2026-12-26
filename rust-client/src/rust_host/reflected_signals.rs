//! Submit only received, schema-typed client-to-server signal events.
use super::{remotes, signals, world::{self, WorldRef}};
use mlua::{Lua, MultiValue, Value};
use serde_json::{json, Number, Value as Json};
use std::{collections::HashSet, rc::Rc};

const MAX_ROWS: usize = 64;
const MAX_ROW_BYTES: usize = 128 * 1024;
const MAX_QUEUE_BYTES: usize = 256 * 1024;

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

/// The Roblox client's replicated-event filter (class, event, mode), read from
/// the static table the client builds at startup (RobloxPlayer, Nov 2026).
/// Events missing here never replicate, whatever the network schema lists
/// (BasePart.Touched, Instance.ChildAdded, ...). Mode 0 entries only travel
/// server to client and mode 8 entries are Studio collaboration traffic; the
/// other modes (1, 2, 4, 5, 6) are events a client may send.
const EVENT_FILTER: &[(&str, &str, u8)] = &[
    ("RemoteEvent", "OnServerEvent", 1),
    ("UnreliableRemoteEvent", "OnServerEvent", 1),
    ("RemoteEvent", "OnRemoteServerEvent", 1),
    ("UnreliableRemoteEvent", "OnRemoteServerEvent", 1),
    ("MarketplaceService", "PromptProductPurchaseFinished", 1),
    ("MarketplaceService", "PromptPurchaseFinished", 1),
    ("MarketplaceService", "PromptPremiumPurchaseFinished", 1),
    ("MarketplaceService", "PromptSubscriptionPurchaseFinished", 1),
    ("MarketplaceService", "MockConfirmUserSubscriptionPurchase", 1),
    ("MarketplaceService", "ConfirmUserSubscriptionPurchase", 1),
    ("MarketplaceService", "PromptBundlePurchaseFinished", 1),
    ("MarketplaceService", "ConfirmPlayerMembership", 1),
    ("MarketplaceService", "MockPurchasePremium", 1),
    ("MarketplaceService", "PromptThirdPartyPurchaseRequested", 0),
    ("MarketplaceService", "PromptNativePurchaseRequested", 0),
    ("MarketplaceService", "PromptNativePurchaseRequestedWithLocalPlayer", 0),
    ("MarketplaceService", "ServerPurchaseVerification", 1),
    ("MarketplaceService", "PromptPurchaseRequested", 0),
    ("MarketplaceService", "PromptProductPurchaseRequested", 0),
    ("MarketplaceService", "PromptGamePassPurchaseRequested", 0),
    ("MarketplaceService", "PromptBundlePurchaseRequested", 0),
    ("MarketplaceService", "ClientPurchaseSuccess", 1),
    ("MarketplaceService", "PromptGamePassPurchaseFinished", 1),
    ("MarketplaceService", "UserSubscriptionStatusChanged", 1),
    ("MarketplaceService", "GamePassFreeTrialRedeemed", 1),
    ("MarketplaceService", "PromptRobloxSubscriptionPurchaseFinished", 1),
    ("MarketplaceService", "RobuxTransferCompleted", 1),
    ("MarketplaceService", "ConfirmPlayerHasRobloxSubscription", 1),
    ("MarketplaceService", "MockPurchaseRobloxSubscription", 1),
    ("MarketplaceService", "RefreshBulkPurchaseRequested", 1),
    ("MarketplaceService", "PromptBulkPurchaseFinished", 1),
    ("RuntimeContentService", "RuntimeContentQuery", 1),
    ("RuntimeContentService", "RuntimeContentShare", 8),
    ("MarketplaceService", "PrepareCollectiblesPurchaseRequested", 1),
    ("MarketplaceService", "PromptCollectibleBundlePurchaseRequested", 1),
    ("CommerceService", "PromptCommerceProductPurchaseFinished", 1),
    ("CommerceService", "FetchReceipt", 1),
    ("Tool", "Activated", 1),
    ("Tool", "Deactivated", 1),
    ("Player", "SimulationRadiusChanged", 5),
    ("Player", "PlayerExperienceSettingsLocaleSetFromLua", 5),
    ("Player", "PlayerChatTranslationSettingsLocaleSetFromLua", 5),
    ("MarketplaceService", "LuaDialogCallbackSignal", 1),
    ("Players", "RequestCloudEditKick", 8),
    ("Players", "RequestCloudEditShutdown", 8),
    ("TeamCreatePublishService", "TeamCreatePlaceUploadRequest", 8),
    ("Players", "TeamCreateServerMessage", 8),
    ("Players", "CloudEditApplyEditsMessage", 8),
    ("CollaboratorsService", "CollaboratorIdleUpdate", 8),
    ("CollaboratorsService", "CollaboratorStatusUpdateRequestedSignal", 8),
    ("CollaboratorsService", "ServerMultiGetCanCollaborateRequested", 8),
    ("AnnotationsService", "AnnotationAdded", 8),
    ("AnnotationsService", "ServerLoadAnnotations", 8),
    ("AnnotationsService", "ServerLoadAnnotationReplies", 8),
    ("AnnotationsService", "ServerLoadResolvedAnnotations", 8),
    ("AnnotationsService", "AnnotationResolved", 8),
    ("AnnotationsService", "AnnotationDeleted", 8),
    ("AnnotationsService", "AnnotationEdited", 8),
    ("FileSyncReplicationService", "UpdateSyncInstances", 8),
    ("LiveScriptingService", "BeginEdit", 8),
    ("LiveScriptingService", "EndEdit", 8),
    ("LiveScriptingService", "SendOperation", 8),
    ("LiveScriptingService", "SendAtomicOperation", 8),
    ("LiveScriptingService", "LiveEditingClientConfiguration", 8),
    ("LiveScriptingService", "BeginEditWithUri", 8),
    ("LiveScriptingService", "SendAtomicOperationWithUri", 8),
    ("RemoteCommandService", "CommandSentFromStudio", 8),
    ("RemoteCommandService", "OneshotCommandSentFromStudio", 8),
    ("RemoteCommandService", "UpdateSentFromStudio", 8),
    ("RemoteCommandService", "StopSentFromStudio", 8),
    ("ScriptScannerService", "RequestKnownScriptGuids", 8),
    ("ScriptScannerService", "RequestMoveSuspiciousScripts", 8),
    ("ActivityHistoryEventService", "WriteActivityHistoryEventFromStudio", 8),
    ("RemoteCursorService", "RequestAllRemoteCursorPositionForScript", 8),
    ("RemoteCursorService", "UpdateClientRemoteCursorPosition", 8),
    ("RemoteCursorService", "RequestAllRemoteCursorPositionForScriptWithUri", 8),
    ("RemoteCursorService", "UpdateClientRemoteCursorPositionWithUri", 8),
    ("VersionControlService", "ScriptStartEdit", 8),
    ("VersionControlService", "ScriptStopEdit", 8),
    ("VersionControlService", "RequestAllEditorsSignal", 8),
    ("VersionControlService", "ScriptBatchCommit", 8),
    ("AvatarSettings", "DiscardRequested", 8),
    ("AvatarSettings", "RefreshPluginState", 8),
    ("Platform", "RemoteDestroyMotor6D", 0),
    ("Platform", "RemoteCreateMotor6D", 0),
    ("SkateboardPlatform", "RemoteDestroyMotor6D", 0),
    ("SkateboardPlatform", "RemoteCreateMotor6D", 0),
    ("Seat", "RemoteDestroySeatWeld", 0),
    ("Seat", "RemoteCreateSeatWeld", 0),
    ("VehicleSeat", "RemoteDestroySeatWeld", 0),
    ("VehicleSeat", "RemoteCreateSeatWeld", 0),
    ("Humanoid", "ServerEquipTool", 2),
    ("Humanoid", "ServerBreakJoints", 2),
    ("Humanoid", "ServerResetCharacter", 2),
    ("Humanoid", "ApplyDescriptionFinished", 2),
    ("Animator", "OnCombinedUpdate", 4),
    ("Animator", "StreamSyncRequest", 4),
    ("Animator", "OnStreamingUpdated2", 4),
    ("Animator", "OnGraphParameterUpdate", 4),
    ("ClickDetector", "MouseActionReplicated", 1),
    ("DragDetector", "DragStartReplicate", 1),
    ("DragDetector", "DragContinueReplicate", 1),
    ("DragDetector", "DragEndReplicate", 1),
    ("ProximityPrompt", "TriggeredActionReplicated", 1),
    ("ProximityPrompt", "TriggerEndedActionReplicated", 1),
    ("ProximityPrompt", "ButtonHoldBeganActionReplicated", 1),
    ("ProximityPrompt", "ButtonHoldEndedActionReplicated", 1),
    ("TestService", "ServerCollectConditionalResult", 1),
    ("TeleportService", "TeleportInitFailedInternal", 1),
    ("TeleportService", "TeleportInProgress", 1),
    ("AvatarCreationService", "RequestAvatarModel", 1),
    ("AvatarCreationService", "RequestAvatarPreviewUrl", 1),
    ("AvatarCreationService", "ReplicateAvatarGenerationImageIdWithErrorType", 1),
    ("AvatarEditorService", "NotifyBustAvatarFetchCache", 1),
    ("GenerationService", "RequestGenerationReplication", 1),
    ("ExperienceAuthService", "ScopeCheckResult", 1),
    ("Player", "Kill", 1),
    ("LogService", "RequestScriptExecutionSignal", 1),
    ("LogService", "RequestServerOutputSignal", 1),
    ("LogService", "RequestServerHttpResultSignal", 1),
    ("LogService", "RequestHttpResultApprovedSignal", 1),
    ("LogService", "RequestSettingsChange", 1),
    ("RemoteFunction", "RemoteOnInvokeServer", 1),
    ("RemoteFunction", "RemoteOnInvokeClient", 0),
    ("RemoteFunction", "RemoteOnInvokeSuccess", 1),
    ("RemoteFunction", "RemoteOnInvokeError", 1),
    ("Sound", "TimePositionUpdatedFromClient", 6),
    ("Sound", "PlayingUpdatedFromClient", 6),
    ("Sound", "playbackActionSync", 6),
    ("SoundService", "RequestSttPlatformToken", 1),
    ("Chat", "ServerToClientUnderOver13FilteredResponseSignal", 0),
    ("Chat", "ClientToServerReportUnfilteredSignal", 1),
    ("Chat", "ClientToServerFilterMessageSignalV2", 1),
    ("TextChatService", "ClientToServerUniverseChatMessageSignalV1", 1),
    ("TextChatService", "ClientToServerUniverseChatMessageSignalV2", 1),
    ("TextChatService", "ClientToServerChatableUserCountRequestSignal", 1),
    ("TextChatService", "ClientToServerChatIsLoadedSignal", 1),
    ("Chat", "ReconcileCommunicationAccessSignal", 1),
    ("Chat", "ModerationModeEnabledChanged", 1),
    ("TextChatService", "OnUserChatSettingUpdateServer", 1),
    ("TextChatService", "ServerToClientMessageReplicateSignal", 0),
    ("TextChatService", "ClientToServerMessageReplicateSignalV2", 1),
    ("TextChatService", "ClientToServerMessageReplicateSignalV3", 1),
    ("TextChatService", "ClientToServerMessageReplicateSignalV4", 1),
    ("FeatureRestrictionManager", "RefreshFeatureRestrictions", 1),
    ("FriendService", "RemoteFriendStatusSignal", 1),
    ("FriendService", "RemoteFriendEventSignal", 1),
    ("HopperBin", "ReplicatedSelected", 1),
    ("BasePart", "NetworkOwnerChanged", 0),
    ("Player", "RemoteFriendRequestSignal", 1),
    ("Player", "SetShutdownMessage", 1),
    ("Player", "ScriptSecurityError", 1),
    ("Player", "RemoteInsert", 1),
    ("Player", "StatsAvailable", 1),
    ("Player", "CloudEditSelectionChanged", 8),
    ("Player", "OnTeleportInternal", 1),
    ("Player", "OverrideStreamRadii", 8),
    ("LocalizationService", "TextScraperClientMessageWithPlayerSignal", 1),
    ("SocialService", "GameInvitePromptClosed", 1),
    ("Players", "PromptGameServerReportEnrichment", 1),
    ("Players", "PromptReportServerEnrichmentAndScan", 1),
    ("Players", "PromptGameServerTargetedChatReportEnrichment", 1),
    ("Players", "PromptGameServerAvatarReportEnrichment", 1),
    ("ArcHandles", "MouseEnter", 1),
    ("ArcHandles", "MouseLeave", 1),
    ("ArcHandles", "MouseDrag", 1),
    ("ArcHandles", "MouseButton1Down", 1),
    ("ArcHandles", "MouseButton1Up", 1),
    ("GuiObject", "MouseEnter", 1),
    ("GuiObject", "MouseLeave", 1),
    ("GuiObject", "MouseMoved", 1),
    ("GuiObject", "MouseWheelForward", 1),
    ("GuiObject", "MouseWheelBackward", 1),
    ("GuiObject", "DragStopped", 1),
    ("GuiObject", "DragBegin", 1),
    ("GuiButton", "MouseButton1Click", 1),
    ("GuiButton", "MouseButton2Click", 1),
    ("GuiButton", "MouseButton1Down", 1),
    ("GuiButton", "MouseButton1Up", 1),
    ("GuiButton", "MouseButton2Down", 1),
    ("GuiButton", "MouseButton2Up", 1),
    ("Handles", "MouseEnter", 1),
    ("Handles", "MouseLeave", 1),
    ("Handles", "MouseDrag", 1),
    ("Handles", "MouseButton1Down", 1),
    ("Handles", "MouseButton1Up", 1),
    ("AdGui", "AdEvent", 1),
    ("AdService", "rewardedVideoAdResultClientToServer", 1),
    ("AdService", "CampaignEligibilityResponseSuccessSignalFromClient", 1),
    ("AdService", "CampaignEligibilityResponseFailureSignalFromClient", 1),
    ("VoiceChatService", "VoiceChatPlayerMuteStateChangedClientToServer", 1),
    ("AvatarChatService", "RefreshClientFeatures", 1),
    ("VoiceChatService", "VoiceChatClientVoiceCapability", 1),
    ("VoiceChatService", "ClientRetryJoin", 1),
    ("VoiceChatService", "VoiceChatClientVoiceCapabilityWithConfig", 1),
    ("VoiceChatService", "ClientRetryJoinWithConfig", 1),
    ("VoiceChatService", "ClientStreamSwitchAck", 1),
    ("VoiceChatService", "UpdateTurnAuthInfoRequest", 1),
    ("VoiceChatService", "ACSCleanup", 1),
    ("VoiceChatService", "PublishingHandshakeInitiated", 1),
    ("VoiceChatService", "RelayCandidatesGathered", 1),
    ("VoiceChatService", "SubscriptionHandshakeAcked", 1),
    ("VoiceChatService", "PublishStateChange", 1),
    ("VoiceChatService", "SubscribeStateChange", 1),
    ("VoiceChatService", "SubscriptionFeedStarted", 1),
    ("VoiceChatService", "SubscriberAudioQualitySample", 1),
    ("AssetService", "AudioMetadataRequest", 1),
    ("PlayerHydrationService", "PlayerHydration", 1),
    ("ScriptProfilerService", "SetProfilingState", 1),
    ("ScriptProfilerService", "RequestData", 1),
    ("ScriptProfilerService", "OnNewData", 1),
    ("HeapProfilerService", "OnNewData", 1),
    ("HeapProfilerService", "RequestData", 1),
    ("CaptureService", "RequestCaptureAndMetadataSignature", 1),
    ("SocialService", "PlayerPartyDataChanged", 1),
    ("SocialService", "ShareSheetClosed", 1),
    ("Player", "RequestStreamingPin", 1),
    ("Player", "RequestStreamingPinByUniqueId", 1),
    ("Player", "NotifyStreamingUnpinned", 1),
    ("Player", "UnpinStreaming", 8),
    ("Player", "SendCameraFrustum", 5),
    ("Player", "SendMaxClientBandwidthBps", 1),
    ("Player", "NotifyAgeCheckPassedReplicated", 1),
    ("VideoService", "PlaybackReport", 1),
    ("PlatformLibraries", "RemoteRequireRequest", 1),
    ("LodDataService", "RequestTranscoderStatusTracking", 1),
];

fn client_may_send(ctx: &WorldRef, id: &str, event: &str) -> bool {
    EVENT_FILTER.iter().any(|(class, name, mode)| {
        *name == event && !matches!(mode, 0 | 8) && world::is_a(ctx, id, class)
    })
}

fn validate_signature_slice(
    snapshot: &super::world::SnapshotMeta,
    class: &str,
    event: &str,
) -> mlua::Result<Vec<Json>> {
    let mut current = class;
    let mut seen = HashSet::new();
    while seen.insert(current) {
        if let Some(types) = snapshot.event_signature(current, event) {
            if types.len() > 256 || types.iter().any(|v| !v.as_u64().is_some_and(|n| n <= 255)) {
                return Err(error("invalid received signal signature"));
            }
            return Ok(types);
        }
        let Some(parent) = snapshot["class_parents"][current].as_str() else {
            break;
        };
        current = parent;
    }
    Err(error("signal has no received replication signature"))
}

/// Whether the server's schema lets this event travel (it gave it a signature).
pub(super) fn has_signature(ctx: &WorldRef, class: &str, event: &str) -> bool {
    validate_signature_slice(&ctx.borrow().snapshot, class, event).is_ok()
}

fn signature(ctx: &WorldRef, class: &str, event: &str) -> mlua::Result<Vec<Json>> {
    let world = ctx.borrow();
    validate_signature_slice(&world.snapshot, class, event)
}

fn valid(value: &Json, kind: u64) -> bool {
    if matches!(kind, 28 | 69) {
        return value.is_null() || value.get("$ref").is_some();
    }
    if matches!(kind, 0 | 3) {
        return value.is_null();
    }
    // A remote call sends any CFrame, NaN and drifted rotations included; a
    // signal's CFrame is written as a property's is, from finite components
    // and a rotation matrix, or the session could not send it.
    if kind == 27 {
        return rove_client_core::rpc::check_signal_cframe(value).is_ok();
    }
    match kind {
        2 | 8 | 33 => value.is_string() || value.get("$bytes_hex").is_some(),
        7 => value.get("$enum").is_some(),
        9 => value.is_boolean(),
        // The general remote codec preserves Luau numeric values as JSON
        // doubles. A reflected integer may therefore arrive as 3.0; retain
        // the exact wire value while checking it matches the received type.
        10 => {
            value.as_i64().is_some_and(|n| i32::try_from(n).is_ok())
                || value.as_f64().is_some_and(|n| {
                    n.is_finite()
                        && n.fract() == 0.0
                        && n >= i32::MIN as f64
                        && n <= i32::MAX as f64
                })
        }
        // int64 (MarketplaceService's userId / productId arguments).
        44 => value.as_i64().is_some(),
        11 => value
            .as_f64()
            .is_some_and(|n| n.is_finite() && n.abs() <= f32::MAX as f64),
        12 => value.as_f64().is_some_and(f64::is_finite),
        13 | 14 | 18 | 19 | 21 | 22 | 27 | 29 | 30 | 31 | 32 | 37 | 40 | 48 | 56 => {
            // These structured values are always emitted by the bounded remote
            // encoder; only accept known, complete tagged forms.
            let tag = match kind {
                13 => "$udim",
                14 => "$udim2",
                18 => "$brickcolor",
                19 => "$color3",
                21 => "$vector2",
                22 => "$vector3",
                27 => "$cframe",
                29 => "$remote_array",
                30 => "$remote_array",
                31 => "$remote_map",
                32 => "$remote_map",
                37 => "$number_range",
                40 => "$rect",
                48 => "$datetime",
                56 => "$buffer_hex",
                _ => return false,
            };
            value.get(tag).is_some()
        }
        _ => false,
    }
}

fn signal_class(ctx: &WorldRef, id: &str) -> mlua::Result<(String, bool)> {
    let world = ctx.borrow();
    if !world.nodes.is_live(id) {
        return Err(error("live signal Instance required"));
    }
    let class = world
        .nodes
        .class_name(id)
        .ok_or_else(|| error("live signal Instance required"))?;
    let server_owned = world.nodes.server_owned(id).unwrap_or(false);
    Ok((class.to_owned(), server_owned))
}

fn diagnostic_token(value: &str, max_chars: usize) -> String {
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '-' | '.'))
        .take(max_chars)
        .collect()
}

fn local_signal_details(lua: &Lua, ctx: &WorldRef, id: &str, class: &str) -> String {
    let node_id = diagnostic_token(id, 96);
    let class = diagnostic_token(class, 48);
    let origin = super::lifecycle::replication_origin_id(lua, id)
        .map(|origin_id| {
            let origin_token = diagnostic_token(&origin_id, 96);
            let world = ctx.borrow();
            match world.nodes.class_name(&origin_id) {
                Some(class_name) => format!(
                    "{origin_token}:{}:server_owned={}",
                    diagnostic_token(class_name, 48),
                    world.nodes.server_owned(&origin_id).unwrap_or(false)
                ),
                None => origin_token,
            }
        })
        .unwrap_or_else(|| "none".into());
    format!(
        "replicatesignal requires a received server-owned signal Instance (class={class}, id={node_id}, server_owned=false, clone_origin={origin})"
    )
}

fn queue(ctx: &WorldRef, row: Json) -> mlua::Result<()> {
    let size = remotes::json_encoded_len(&row);
    let mut world = ctx.borrow_mut();
    let events = world
        .effects
        .entry("remote_server_events")
        .or_insert_with(|| Json::Array(Vec::new()));
    let rows = events
        .as_array()
        .ok_or_else(|| error("signal replication queue is invalid"))?;
    let count = rows.len();
    let bytes = rows
        .iter()
        .map(remotes::json_encoded_len)
        .fold(0usize, usize::saturating_add);
    if count >= MAX_ROWS || size > MAX_ROW_BYTES || bytes.saturating_add(size) > MAX_QUEUE_BYTES {
        return Err(error("signal replication queue limit exceeded"));
    }
    world
        .effects
        .get_mut("remote_server_events")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .push(row);
    Ok(())
}

/// Encode a client-to-server event with the types the server's schema gives it
/// and queue it for the session to send, as the engine does for its own events
/// (TextChannel:SendAsync's ClientToServerMessageReplicateSignalV4).
pub(super) fn queue_typed(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    class: &str,
    event: &str,
    values: Vec<Value>,
) -> mlua::Result<()> {
    let types = signature(ctx, class, event)?;
    if types.len() != values.len() {
        return Err(error(
            "signal argument count does not match received signature",
        ));
    }
    // Match the pinned VM's native Int32 conversion, including its
    // fractional/overflow behavior, instead of Rust's saturating cast.
    let mut serialized = MultiValue::new();
    for (value, kind) in values.into_iter().zip(types.iter()) {
        if kind.as_u64() == Some(10) {
            if !matches!(&value, Value::Integer(_) | Value::Number(_))
                || matches!(&value, Value::Number(n) if !n.is_finite())
            {
                return Err(error("signal Int32 argument must be a finite number"));
            }
            let integer: i32 = unsafe {
                lua.exec_raw((value,), |state| {
                    let top = mlua::ffi::lua_gettop(state);
                    let integer =
                        mlua::ffi::lua_tointegerx_(state, top, std::ptr::null_mut());
                    mlua::ffi::lua_settop(state, top - 1);
                    mlua::ffi::lua_pushnumber(state, integer as f64);
                })?
            };
            serialized.push_back(Value::Integer(integer as i64));
        } else {
            serialized.push_back(value);
        }
    }
    let mut encoded = remotes::encode_args(lua, ctx, &serialized)?;
    for (value, kind) in encoded.iter_mut().zip(types.iter()) {
        if kind.as_u64() == Some(10) {
            // Luau numbers are encoded by the shared remote serializer
            // as JSON doubles. The reflected wire format uses Int32,
            // so canonicalize exact in-range values to JSON integers.
            let integer = value
                .as_i64()
                .or_else(|| {
                    value
                        .as_f64()
                        .filter(|n| {
                            n.is_finite()
                                && n.fract() == 0.0
                                && *n >= i32::MIN as f64
                                && *n <= i32::MAX as f64
                        })
                        .map(|n| n as i64)
                })
                .filter(|n| i32::try_from(*n).is_ok())
                .ok_or_else(|| error("signal Int32 argument must be an exact integer"))?;
            *value = Json::Number(Number::from(integer));
        }
        if kind.as_u64() == Some(44) {
            // Luau numbers arrive as JSON doubles; int64 goes as an exact integer.
            if let Some(n) = value.as_f64().filter(|n| {
                n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0
            }) {
                if value.as_i64().is_none() {
                    *value = Json::Number(Number::from(n as i64));
                }
            }
        }
        if !valid(value, kind.as_u64().unwrap_or(u64::MAX)) {
            return Err(error("signal argument does not match received signature"));
        }
    }
    queue(
        ctx,
        json!({"node":id,"event":event,"argument_types":types,"arguments":encoded}),
    )
}

pub(super) fn install(lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    let globals = lua.globals();
    let weak = Rc::downgrade(ctx);
    let replicate = lua.create_function(move |lua, mut args: MultiValue| {
        let ctx = weak
            .upgrade()
            .ok_or_else(|| error("signal world has been released"))?;
        let signal = args.pop_front().unwrap_or(Value::Nil);
        let (id, event) = signals::replicated_key(lua, &ctx, &signal)?;
        if signals::is_instance_closed(lua, &ctx, &id) {
            return Err(error("live signal Instance required"));
        }
        let (class, received) = signal_class(&ctx, &id)?;
        if !received {
            return Err(error(local_signal_details(lua, &ctx, &id, &class)));
        }
        // A live session (its world has applied server updates) sends the
        // queued row like any remote; only a one-shot snapshot run has no sender.
        {
            let world = ctx.borrow();
            if world.snapshot["persistent"] != true && world.sequence == 0 {
                return Err(error("persistent client session required"));
            }
        }
        let values: Vec<Value> = args.into_iter().collect();
        queue_typed(lua, &ctx, &id, &class, &event, values)
    })?;
    super::closures::mark_executor_closure(lua, &replicate)?;
    globals.set("replicatesignal", replicate)?;

    let can_weak = Rc::downgrade(ctx);
    let can_replicate = lua.create_function(move |lua, mut args: MultiValue| {
        let ctx = can_weak
            .upgrade()
            .ok_or_else(|| error("signal world has been released"))?;
        let signal = args.pop_front().unwrap_or(Value::Nil);
        let (id, event) = signals::replicated_key(lua, &ctx, &signal)?;
        if signals::is_instance_closed(lua, &ctx, &id) || !client_may_send(&ctx, &id, &event) {
            return Ok(false);
        }
        let world = ctx.borrow();
        if !world.nodes.is_live(&id) || world.nodes.server_owned(&id) != Some(true) {
            return Ok(false);
        }
        let Some(class) = world.nodes.class_name(&id) else {
            return Ok(false);
        };
        Ok(validate_signature_slice(&world.snapshot, class, &event).is_ok())
    })?;
    super::closures::mark_executor_closure(lua, &can_replicate)?;
    globals.set("cansignalreplicate", can_replicate)?;

    // getsignalarguments(signal) lists the type of each argument the signal passes;
    // getsignalargumentsinfo(signal) the same as {Name, Type} tables. Both read the API
    // description of the event, nearest declaring class first.
    for (name, with_names) in [("getsignalarguments", false), ("getsignalargumentsinfo", true)] {
        let weak = Rc::downgrade(ctx);
        let arguments = lua.create_function(move |lua, mut args: MultiValue| {
            let ctx = weak
                .upgrade()
                .ok_or_else(|| error("signal world has been released"))?;
            let signal = args.pop_front().unwrap_or(Value::Nil);
            let (id, event) = signals::replicated_key(lua, &ctx, &signal)?;
            let class = ctx.borrow().nodes.class_name(&id).unwrap_or_default().to_owned();
            let parameters = super::world::class_chain(&class)
                .iter()
                .find_map(|ancestor| super::enums::api_event_parameters(ancestor, &event));
            let list = lua.create_table_with_capacity(parameters.as_ref().map_or(0, |p| p.len()), 0)?;
            for (parameter, type_name) in parameters.into_iter().flatten() {
                if with_names {
                    let entry = lua.create_table_with_capacity(0, 2)?;
                    entry.set("Name", parameter)?;
                    entry.set("Type", type_name)?;
                    list.raw_push(entry)?;
                } else {
                    list.raw_push(type_name)?;
                }
            }
            Ok(list)
        })?;
        super::closures::mark_executor_closure(lua, &arguments)?;
        globals.set(name, arguments)?;
    }

    // getsignalwhitelist() lists the events a client may replicate to the server, as
    // {Event, Parent} with Parent the declaring class: those the server's schema gives a
    // replication signature, and the engine's own client-to-server events.
    let weak = Rc::downgrade(ctx);
    let whitelist = lua.create_function(move |lua, ()| {
        let ctx = weak
            .upgrade()
            .ok_or_else(|| error("signal world has been released"))?;
        let mut entries: std::collections::BTreeSet<(String, String)> = CLIENT_REPLICATED_EVENTS
            .iter()
            .map(|(class, event)| ((*class).to_owned(), (*event).to_owned()))
            .collect();
        entries.extend(ctx.borrow().snapshot.event_signature_names());
        let list = lua.create_table_with_capacity(entries.len(), 0)?;
        for (class, event) in entries {
            let entry = lua.create_table_with_capacity(0, 2)?;
            entry.set("Event", event)?;
            entry.set("Parent", class)?;
            list.raw_push(entry)?;
        }
        Ok(list)
    })?;
    super::closures::mark_executor_closure(lua, &whitelist)?;
    globals.set("getsignalwhitelist", whitelist)?;
    Ok(())
}

/// The engine's client-to-server events (Roblox's API dump: hidden events a client fires
/// for the server, such as a prompt's trigger).
const CLIENT_REPLICATED_EVENTS: &[(&str, &str)] = &[
    ("ClickDetector", "MouseActionReplicated"),
    ("DragDetector", "DragContinueReplicate"),
    ("DragDetector", "DragEndReplicate"),
    ("DragDetector", "DragStartReplicate"),
    ("DragDetector", "RestartPhysicalDragReplicate"),
    ("HopperBin", "ReplicatedSelected"),
    ("ProximityPrompt", "ButtonHoldBeganActionReplicated"),
    ("ProximityPrompt", "ButtonHoldEndedActionReplicated"),
    ("ProximityPrompt", "TriggerEndedActionReplicated"),
    ("ProximityPrompt", "TriggeredActionReplicated"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust_host::world::World;
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};

    fn setup(snapshot: Json) -> (Lua, WorldRef) {
        let ctx = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let lua = Lua::new();
        super::super::install_bindings(&lua, &ctx).unwrap();
        (lua, ctx)
    }

    #[test]
    fn sends_only_exact_received_typed_events_and_coerces_integral_numbers() {
        let snapshot = json!({"version":1,"sequence":0,"persistent":true,
            "class_event_signatures":{"TextButton":{"MouseWheelForward":[10,10]}},
            "nodes":[{"id":"game","class_name":"DataModel","name":"game"},
                {"id":"button","class_name":"TextButton","name":"Button","parent":"game","server_owned":true,"properties":{}}]});
        let (lua, ctx) = setup(snapshot);
        lua.load("replicatesignal(game.Button.MouseWheelForward, 3.0, -2147483648)")
            .exec()
            .unwrap();
        assert_eq!(
            ctx.borrow().effects["remote_server_events"],
            json!([{
                "node":"button","event":"MouseWheelForward","argument_types":[10,10],"arguments":[3,-2147483648]
            }])
        );
        lua.load("replicatesignal(game.Button.MouseWheelForward,3.5,-2.9)")
            .exec()
            .unwrap();
        assert_eq!(
            ctx.borrow().effects["remote_server_events"][1]["arguments"],
            json!([3, -2])
        );
        lua.load("replicatesignal(game.Button.MouseWheelForward,3,2147483648)")
            .exec()
            .unwrap();
        assert!(
            ctx.borrow().effects["remote_server_events"][2]["arguments"][1]
                .as_i64()
                .is_some_and(|n| i32::try_from(n).is_ok())
        );
        assert!(!lua
            .load("return pcall(replicatesignal,game.Button.MouseWheelForward,0/0,2)")
            .eval::<bool>()
            .unwrap());
        assert!(
            lua.load("return pcall(replicatesignal,game.Button.MouseWheelForward,3)")
                .eval::<bool>()
                .unwrap()
                == false
        );
        assert!(!lua
            .load("local ok=pcall(replicatesignal,game.Button.MouseButton1Click); return ok")
            .eval::<bool>()
            .unwrap());
        assert_eq!(
            ctx.borrow().effects["remote_server_events"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn rejects_local_nodes_forged_handles_wrong_worlds_and_bad_references() {
        let snapshot = json!({"version":1,"sequence":0,"persistent":true,
            "class_event_signatures":{"TextButton":{"MouseWheelForward":[10]}},
            "nodes":[{"id":"game","class_name":"DataModel","name":"game"},
                {"id":"local","class_name":"TextButton","name":"Local","parent":"game","server_owned":false,"properties":{}}]});
        let (lua, ctx) = setup(snapshot);
        let (ok, message): (bool, String) = lua
            .load("local ok,message=pcall(replicatesignal,game.Local.MouseWheelForward,1); return ok,tostring(message)")
            .eval()
            .unwrap();
        assert!(!ok);
        assert!(message.contains("class=TextButton"), "{message}");
        assert!(message.contains("id=local"), "{message}");
        assert!(message.contains("server_owned=false"), "{message}");
        assert!(message.contains("clone_origin=none"), "{message}");
        assert!(
            lua.load("return pcall(replicatesignal,setmetatable({},{}),1)")
                .eval::<bool>()
                .unwrap()
                == false
        );
        assert!(ctx.borrow().effects.get("remote_server_events").is_none());
    }

    #[test]
    fn cansignalreplicate_validates_world_ownership_signatures_and_lifecycle() {
        let too_many_args: Vec<u64> = vec![10; 257];
        let snapshot = json!({
            "version": 1,
            "sequence": 0,
            "persistent": false,
            "class_parents": {"TextButton": "GuiButton"},
            "class_events": {
                "GuiButton": ["Activated"],
                "TextButton": ["MouseWheelForward", "InvalidKind", "TooManyArgs"]
            },
            "class_event_signatures": {
                "GuiButton": {"Activated": []},
                "TextButton": {
                    "MouseWheelForward": [10, 10],
                    "InvalidKind": [300],
                    "TooManyArgs": too_many_args
                }
            },
            "nodes": [
                {"id": "game", "class_name": "DataModel", "name": "game", "server_owned": true},
                {"id": "btn", "class_name": "TextButton", "name": "Button", "parent": "game", "server_owned": true, "properties": {}},
                {"id": "local", "class_name": "TextButton", "name": "Local", "parent": "game", "server_owned": false, "properties": {}}
            ]
        });
        let (lua, ctx) = setup(snapshot.clone());
        let other_ctx = Rc::new(RefCell::new(World::from_snapshot(&snapshot, None).unwrap()));
        let foreign_sig = signals::signal(&lua, &other_ctx, "btn", "MouseWheelForward").unwrap();
        assert!(!lua
            .globals()
            .get::<mlua::Function>("cansignalreplicate")
            .unwrap()
            .call::<bool>(foreign_sig)
            .is_ok());

        lua.load(
            r#"
            assert(cansignalreplicate(game.Button.MouseWheelForward) == true)
            -- Activated has a schema signature but is not in the Roblox
            -- client's event filter (RobloxPlayer, Nov 2026), so it never
            -- replicates.
            assert(cansignalreplicate(game.Button.Activated) == false)
            assert(cansignalreplicate(game.Button.MouseButton1Click) == false)
            assert(cansignalreplicate(game.Button.InvalidKind) == false)
            assert(cansignalreplicate(game.Button.TooManyArgs) == false)
            assert(cansignalreplicate(game.Local.MouseWheelForward) == false)
            assert(cansignalreplicate(game.Local.Activated) == false)
            "#,
        )
        .exec()
        .unwrap();

        signals::cleanup_instance(&lua, &ctx, "btn").unwrap();
        assert!(!lua
            .load("return cansignalreplicate(game.Button.MouseWheelForward)")
            .eval::<bool>()
            .unwrap());
        assert!(!lua
            .load("return pcall(replicatesignal, game.Button.MouseWheelForward, 1, 2)")
            .eval::<bool>()
            .unwrap());
    }
}
