use ss_server::{
    config::Storage, create_state_in, port_groups::Operation, port_meta_store, set_alias_and_notify,
};
use std::{
    fs,
    time::{Duration, SystemTime},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_mtime_different_roots() {
    let parent = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let build = |name: &'static str| {
        let storage = Storage::open(parent.join(name)).unwrap();
        tokio::spawn(async move {
            let root = storage.root();
            let ssh = serde_json::json!([{"id":name,"host":"192.0.2.1","port":22,"username":"test","auth":{"type":"agent"}}]);
            fs::write(root.join("ssh_hosts.json"), ssh.to_string()).unwrap();
            let remote = serde_json::json!([{"id":name,"host":"127.0.0.1","port":18700}]);
            fs::write(root.join("remotes.json"), remote.to_string()).unwrap();
            let state = create_state_in(&storage);
            set_alias_and_notify(&state, "COM7", Some(name.to_owned())).unwrap();
            set_alias_and_notify(
                &state,
                &format!("{name}::shell"),
                Some(format!("alias-{name}")),
            )
            .unwrap();
            state
                .port_groups
                .update(Operation::Create { name: name.into() })
                .unwrap();
            fs::File::options()
                .write(true)
                .open(root.join("ports.json"))
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1700000000))
                .unwrap();
            (storage, state, name)
        })
    };
    let (a, b) = tokio::join!(build("left"), build("right"));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_ne!(a.1.instance_id, b.1.instance_id);
    assert!(!std::sync::Arc::ptr_eq(
        a.1.ssh.recovery().scanner(),
        b.1.ssh.recovery().scanner()
    ));
    for (storage, original, name) in [&a, &b, &a, &b] {
        let state = create_state_in(storage);
        assert_eq!(state.instance_id, original.instance_id);
        assert_eq!(state.port_groups.get().unwrap().data.names, [*name]);
        let hosts = state.ssh.registry_snapshot();
        assert_eq!(hosts[0].id, *name);
        assert_eq!(hosts[0].endpoints[0].alias, Some(format!("alias-{name}")));
        assert!(state.devices.is_registered(name));
        assert_eq!(
            port_meta_store::load_at(storage.root())["COM7"]
                .alias
                .as_deref(),
            Some(*name)
        );
        assert_eq!(state.addresses.resolve_for_test(name), "COM7");
    }
    fs::remove_dir_all(parent).unwrap();
}
