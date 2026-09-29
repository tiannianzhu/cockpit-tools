use crate::modules::minimax_code_instance::{
    create_instance, delete_instance, get_default_instances_root_dir, load_instance_store,
    CreateInstanceParams,
};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const FIXTURE_ROOT: &str = "COCKPIT_MINIMAX_INSTANCE_TEST_ROOT";

// Only the isolated child process substitutes the OS trash operation.
pub(super) fn trash_fixture(source: &Path) -> Option<Result<(), String>> {
    let root = PathBuf::from(std::env::var_os(FIXTURE_ROOT)?);
    assert_eq!(
        source.parent().unwrap(),
        root.join("instances/minimax_code")
    );
    let trash = root.join("trash");
    if !trash.exists() {
        return Some(Err("fixture trash failure".to_string()));
    }
    Some(fs::rename(source, trash.join(source.file_name().unwrap())).map_err(|err| err.to_string()))
}

#[test]
fn create_and_delete_empty_instance_uses_managed_root() {
    let Some(temp_root) = std::env::var_os(FIXTURE_ROOT).map(PathBuf::from) else {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let name = format!(
            "{}::create_and_delete_empty_instance_uses_managed_root",
            module_path!().split_once("::").unwrap().1,
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(FIXTURE_ROOT, &root)
            .env("COCKPIT_TOOLS_TEST_DATA_DIR", &root)
            .env("COCKPIT_TOOLS_DATA_DIR", &root)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    };

    let root = get_default_instances_root_dir().expect("managed root");
    assert_eq!(
        root,
        temp_root.join("instances").join("minimax_code"),
        "受管实例根应跟随 COCKPIT_TOOLS_DATA_DIR"
    );
    let instance_dir = root.join(format!("test-{}", Uuid::new_v4().simple()));

    let instance = create_instance(CreateInstanceParams {
        name: "managed-round-trip".to_string(),
        user_data_dir: instance_dir.to_string_lossy().to_string(),
        working_dir: None,
        extra_args: String::new(),
        bind_account_id: None,
        copy_source_instance_id: None,
        init_mode: Some("empty".to_string()),
    })
    .expect("create instance");

    assert!(instance_dir.is_dir(), "empty 模式应创建实例 data root");
    assert!(instance.bind_account_id.is_none());
    assert!(
        load_instance_store()
            .expect("load store")
            .instances
            .iter()
            .any(|item| item.id == instance.id),
        "新实例应写入实例存储"
    );

    let marker = "instance contents";
    fs::write(instance_dir.join("fixture.txt"), marker).expect("write instance contents");
    let error = delete_instance(&instance.id).expect_err("trash failure must propagate");
    assert_eq!(error, "fixture trash failure");
    assert!(instance_dir.is_dir(), "失败后应保留实例目录");
    assert!(
        load_instance_store()
            .expect("reload after failure")
            .instances
            .iter()
            .any(|item| item.id == instance.id),
        "失败后应保留实例登记"
    );

    // Only replace the OS trash operation; retain ownership checks and store updates.
    let trash_dir = temp_root.join("trash");
    fs::create_dir(&trash_dir).expect("create fixture trash");
    let trashed_instance = trash_dir.join(instance_dir.file_name().unwrap());
    delete_instance(&instance.id).expect("delete instance");
    assert_eq!(
        fs::read_to_string(trashed_instance.join("fixture.txt"))
            .expect("read trashed instance contents"),
        marker
    );
    assert!(!instance_dir.exists(), "删除实例应移除其 data root");
    assert!(
        !load_instance_store()
            .expect("reload")
            .instances
            .iter()
            .any(|item| item.id == instance.id),
        "删除后实例不应仍存在于存储中"
    );
}
