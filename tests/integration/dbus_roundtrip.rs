use shared::dbus::{
    DAEMON_INTERFACE, DEVICES_INTERFACE, EFFECTS_INTERFACE, OBJECT_PATH, SERVICE_NAME,
};

#[test]
fn dbus_contract_constants_match_prd() {
    assert_eq!(SERVICE_NAME, "io.github.dgarfias.openwebcamstudio.Daemon");
    assert_eq!(OBJECT_PATH, "/io/github/dgarfias/openwebcamstudio/Daemon");
    assert_eq!(
        DAEMON_INTERFACE,
        "io.github.dgarfias.openwebcamstudio.Daemon1"
    );
    assert_eq!(
        EFFECTS_INTERFACE,
        "io.github.dgarfias.openwebcamstudio.Effects1"
    );
    assert_eq!(
        DEVICES_INTERFACE,
        "io.github.dgarfias.openwebcamstudio.Devices1"
    );
}

#[tokio::test]
#[ignore = "requires a running open-webcam-studio-daemon instance on the session bus"]
async fn daemon_status_roundtrip() -> anyhow::Result<()> {
    let conn = zbus::Connection::session().await?;
    let proxy = zbus::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, DAEMON_INTERFACE).await?;
    let status = proxy.get_property::<String>("Status").await?;
    assert!(matches!(
        status.as_str(),
        "stopped" | "starting" | "running" | "idle" | "error"
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a running open-webcam-studio-daemon instance on the session bus"]
async fn daemon_set_inference_provider_roundtrip() -> anyhow::Result<()> {
    let conn = zbus::Connection::session().await?;
    let proxy = zbus::Proxy::new(&conn, SERVICE_NAME, OBJECT_PATH, DAEMON_INTERFACE).await?;

    let res = proxy
        .call::<_, _, ()>("SetInferenceProvider", &("invalid_foo"))
        .await;
    assert!(res.is_err());

    proxy
        .call::<_, _, ()>("SetInferenceProvider", &("cpu"))
        .await?;
    let caps = proxy
        .get_property::<shared::dbus::VariantMap>("Capabilities")
        .await?;
    let req = caps
        .get("inference_requested")
        .and_then(shared::dbus::value_as_string);
    assert_eq!(req.as_deref(), Some("cpu"));

    proxy
        .call::<_, _, ()>("SetInferenceProvider", &("auto"))
        .await?;
    Ok(())
}
