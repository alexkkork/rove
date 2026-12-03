//! Roblox's callback members (`TextChatService.OnIncomingMessage`,
//! `MarketplaceService.ProcessReceipt`, `DataModel.OnClose`, ...) that Rove
//! has no behaviour for. Like Roblox (checked on a server): assigning any
//! value is accepted, and reading one is an error. BindableFunction.OnInvoke
//! and RemoteFunction.OnClientInvoke have their own implementations.
use super::world::{self, WorldRef};
use mlua::{Lua, Value};

/// (declaring class, member), from the API dump; the ones Rove implements
/// elsewhere are left out.
const CALLBACKS: &[(&str, &str)] = &[
    ("AdService", "OnImmersiveBrandedAdDisclosureButtonActivated"),
    ("AdService", "onDemandVideoPlayInUI"),
    ("AdGui", "OnAdEvent"),
    ("GuiService", "SendCoreUiNotification"),
    ("IntegrityService", "EvaluatePlayerDeviceTrust"),
    ("MarketplaceService", "ProcessReceipt"),
    ("Plugin", "ProcessAssetInsertionDrag"),
    ("Plugin", "ProcessAssetInsertionDrop"),
    ("RemoteFunction", "OnServerInvoke"),
    ("ScriptDebuggerService", "OnStopped"),
    ("DataModel", "OnClose"),
    ("SocialService", "OnCallInviteInvoked"),
    ("TextChannel", "OnIncomingMessage"),
    ("TextChannel", "ShouldDeliverCallback"),
    ("TextChatService", "OnBubbleAdded"),
    ("TextChatService", "OnChatWindowAdded"),
    ("TextChatService", "OnIncomingMessage"),
];

const REGISTRY: &str = "Rove.CallbackMembers";

fn declaring(ctx: &WorldRef, id: &str, key: &str) -> Option<&'static str> {
    CALLBACKS.iter().find(|(class, member)| *member == key && world::is_a(ctx, id, class)).map(|(class, _)| *class)
}

/// Whether `key` is one of these callback members on this instance.
pub(crate) fn is_member(ctx: &WorldRef, id: &str, key: &str) -> bool {
    declaring(ctx, id, key).is_some()
}

/// The value a script assigned (kept for engine code that may call it, and
/// returned by the executor's getcallbackvalue).
pub(crate) fn assigned(lua: &Lua, id: &str, key: &str) -> mlua::Result<Value> {
    match lua.named_registry_value::<Option<mlua::Table>>(REGISTRY)? {
        Some(t) => t.raw_get(format!("{id}\0{key}")),
        None => Ok(Value::Nil),
    }
}

fn getter(_lua: &Lua, ctx: &WorldRef, id: &str, key: &str) -> mlua::Result<Option<Value>> {
    match declaring(ctx, id, key) {
        Some(class) => Err(mlua::Error::RuntimeError(format!(
            "{key} is a callback member of {class}; you can only set the callback value, get is not available"
        ))),
        None => Ok(None),
    }
}

fn setter(lua: &Lua, ctx: &WorldRef, id: &str, key: &str, value: Value) -> mlua::Result<bool> {
    if declaring(ctx, id, key).is_none() {
        return Ok(false);
    }
    let table = match lua.named_registry_value::<Option<mlua::Table>>(REGISTRY)? {
        Some(t) => t,
        None => {
            let t = lua.create_table()?;
            lua.set_named_registry_value(REGISTRY, &t)?;
            t
        }
    };
    table.raw_set(format!("{id}\0{key}"), value)?;
    Ok(true)
}

pub(super) fn install(_lua: &Lua, ctx: &WorldRef) -> mlua::Result<()> {
    for (_, member) in CALLBACKS {
        world::register_keyed_getter(ctx, member, getter);
        world::register_keyed_setter(ctx, member, setter);
    }
    Ok(())
}
