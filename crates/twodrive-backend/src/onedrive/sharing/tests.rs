use super::*;
use std::time::Duration;
use tiny_http::{Response, Server};
use twodrive_core::MetadataEntry;

const PATH: &str = "/team #1";
const PERMISSIONS: &str = "/v1.0/drives/d/items/remote/permissions";
const ITEM: &str = "/v1.0/drives/d/root:/team%20%231?$select=id,webUrl";
const DRIVE: &str = "/v1.0/me/drive?$select=id,driveType";

fn target() -> String {
    fingerprint(&json!(["d", "remote", PATH]))
}
fn link() -> Value {
    json!({"id":"id/1","roles":["read"],"link":{"type":"view","scope":"anonymous",
        "webUrl":"https://example.invalid/share?private=1"}})
}
fn drive(kind: &str) -> Value {
    json!({"id":"d","driveType":kind})
}
fn item() -> Value {
    json!({"id":"remote","webUrl":"https://example.invalid/item"})
}

type Step = (&'static str, &'static str, Value, u16, Value);

fn get(path: &'static str, reply: Value) -> Step {
    ("GET", path, Value::Null, 200, reply)
}

// Every expected request is accounted for, including the absence of content
// downloads, unintended retries, mutations after validation failures, etc.
fn exchange(command: Value, steps: Vec<Step>) -> Result<Value> {
    let tmp = tempfile::tempdir()?;
    let db = Database::new(tmp.path().join("db"));
    db.init()?;
    db.upsert_metadata(&MetadataEntry::new_file("remote", PATH, 20, 1, "etag"))?;
    let server = Server::http("127.0.0.1:0").unwrap();
    let backend = browse::tests::backend_at(&server, tmp.path().to_owned());
    let request = serde_json::from_value(json!({"path":PATH,
        "target":if command["action"]=="list"{None}else{Some(target())},"command":command}))?;
    let handle =
        std::thread::spawn(move || {
            for (method, path, body, status, response) in steps {
                let mut req = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .expect("missing Graph request");
                assert_eq!(req.method().as_str(), method);
                assert_eq!(req.url(), path);
                assert!(req.headers().iter().any(|h| h.field.equiv("Authorization")
                    && h.value.as_str() == "Bearer synthetic-access"));
                let mut raw = String::new();
                req.as_reader().read_to_string(&mut raw).unwrap();
                if body.is_null() {
                    assert!(raw.is_empty())
                } else {
                    assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), body)
                }
                req.respond(
                    Response::from_string(if status == 204 {
                        String::new()
                    } else {
                        response.to_string()
                    })
                    .with_status_code(status),
                )
                .unwrap();
            }
            assert!(
                server
                    .recv_timeout(Duration::from_millis(80))
                    .unwrap()
                    .is_none()
            );
        });
    let result = backend.share(&db, request);
    handle.join().unwrap();
    assert_eq!(db.get_by_path(PATH)?.unwrap().state, FileState::OnlineOnly);
    result
}

#[test]
fn page_and_copy_only_on_explicit_request() {
    let listed=exchange(json!({"action":"list"}),vec![
        get(DRIVE,drive("business")),
        get(PERMISSIONS,json!({"value":[],"@odata.nextLink":format!("https://graph.microsoft.com{PERMISSIONS}?page=2")})),
        get("/v1.0/drives/d/items/remote/permissions?page=2",json!({"value":[link()]})),
        get(ITEM,item())]).unwrap();
    assert_eq!(listed["target"], target());
    assert_eq!(listed["personal"], false);
    assert!(!listed.to_string().contains("private=1"));
    let row = &listed["permissions"][0];
    assert_eq!(row["copy"], true);
    let copy = |resolved: Value| {
        exchange(
            json!({"action":"copy","key":row["key"]}),
            vec![
                get(DRIVE, drive("business")),
                get(PERMISSIONS, json!({"value":[link()]})),
                get(ITEM, item()),
                get(
                    "/v1.0/shares/u!aHR0cHM6Ly9leGFtcGxlLmludmFsaWQvc2hhcmU_cHJpdmF0ZT0x/driveItem?$select=id,parentReference",
                    resolved,
                ),
            ],
        )
    };
    let copied = copy(json!({"id":"remote","parentReference":{"driveId":"d"}})).unwrap();
    assert_eq!(copied["url"], link()["link"]["webUrl"]);
    for (id, drive) in [("parent", "d"), ("remote", "other")] {
        assert_eq!(
            copy(json!({"id":id,"parentReference":{"driveId":drive}}))
                .unwrap_err()
                .to_string(),
            "link_mismatch"
        );
    }
}

#[test]
fn create_checks_scope_role_password_and_expiry_before_returning_url() {
    let exp = "2099-01-02T00:00:00Z";
    let command = json!({"action":"create","role":"read","scope":"anonymous","password":"fake-secret","expires":exp});
    let mut protected = link();
    protected["hasPassword"] = json!(true);
    protected["expirationDateTime"] = json!(exp);
    let mut wrong = protected.clone();
    wrong["link"]["scope"] = json!("organization");
    let mut edit = protected.clone();
    edit["roles"] = json!(["write"]);
    let mut stale = protected.clone();
    stale["expirationDateTime"] = json!("2099-05-05T00:00:00Z");
    for (status, p, ok) in [
        (201, protected.clone(), true),
        (200, protected, false),
        (201, wrong, false),
        (201, edit, false),
        (201, stale, false),
        (201, link(), false),
        (403, json!({"error":"fake-secret"}), false),
    ] {
        let result = exchange(
            command.clone(),
            vec![
                get(DRIVE, drive("personal")),
                get(ITEM, item()),
                (
                    "POST",
                    "/v1.0/drives/d/items/remote/createLink",
                    json!({"scope":"anonymous","type":"view","password":"fake-secret",
                "expirationDateTime":exp,"retainInheritedPermissions":true}),
                    status,
                    p,
                ),
            ],
        );
        assert_eq!(result.is_ok(), ok);
        if let Err(e) = result {
            assert!(!format!("{e:?}").contains("fake-secret"));
        }
    }
}

#[test]
fn organization_edit_link_reuse_and_direct_grant_are_separate() {
    let mut existing = link();
    existing["roles"] = json!(["write"]);
    existing["link"]["scope"] = json!("organization");
    existing["link"]["type"] = json!("edit");
    assert_eq!(describe(&existing, true).unwrap()["change"], false);
    let result = exchange(
        json!({"action":"create","role":"write","scope":"organization"}),
        vec![
            get(DRIVE, drive("business")),
            get(ITEM, item()),
            (
                "POST",
                "/v1.0/drives/d/items/remote/createLink",
                json!({"scope":"organization","type":"edit","retainInheritedPermissions":true}),
                200,
                existing,
            ),
        ],
    )
    .unwrap();
    assert_eq!(result["reused"], true);
    let result=exchange(json!({"action":"grant","role":"read","email":"test@example.invalid"}),vec![
        get(DRIVE,drive("business")),get(ITEM,item()),
        ("POST","/v1.0/drives/d/items/remote/invite",json!({"requireSignIn":true,"sendInvitation":false,
            "retainInheritedPermissions":true,"roles":["read"],"recipients":[{"email":"test@example.invalid"}]}),
            200,json!({"value":[{"id":"grant","roles":["read"]}]}))]).unwrap();
    assert_eq!(result["url"], item()["webUrl"]);
}

#[test]
fn change_and_revoke_revalidate_the_selected_permission() {
    let key = describe(&link(), true).unwrap()["key"].clone();
    for (command, method, body, status, response) in [
        (
            json!({"action":"change","key":key,"role":"write"}),
            "PATCH",
            json!({"roles":["write"]}),
            200,
            json!({"id":"id/1","roles":["write"]}),
        ),
        (
            json!({"action":"revoke","key":key}),
            "DELETE",
            Value::Null,
            204,
            Value::Null,
        ),
    ] {
        exchange(
            command,
            vec![
                get(DRIVE, drive("personal")),
                get(PERMISSIONS, json!({"value":[link()]})),
                get(ITEM, item()),
                (
                    method,
                    "/v1.0/drives/d/items/remote/permissions/id%2F1",
                    body,
                    status,
                    response,
                ),
            ],
        )
        .unwrap();
    }
    let mut changed = link();
    changed["link"]["webUrl"] = json!("https://example.invalid/replaced");
    let mut inherited = link();
    inherited["inheritedFrom"] = json!({"id":"parent"});
    for (p, k) in [
        (changed, key),
        (
            inherited.clone(),
            describe(&inherited, true).unwrap()["key"].clone(),
        ),
    ] {
        assert!(
            exchange(
                json!({"action":"revoke","key":k}),
                vec![
                    get(DRIVE, drive("personal")),
                    get(PERMISSIONS, json!({"value":[p]})),
                    get(ITEM, item())
                ]
            )
            .is_err()
        );
    }
}

#[test]
fn ignore_unsafe_urls_and_protect_owners_and_expired_links() {
    let mut p = link();
    p["link"]["webUrl"] = json!("file:///secret");
    assert_eq!(describe(&p, true).unwrap()["copy"], false);
    p = link();
    p["expirationDateTime"] = json!("2000-01-01T00:00:00Z");
    assert_eq!(describe(&p, true).unwrap()["copy"], false);
    assert_eq!(describe(&p, true).unwrap()["revoke"], true);
    let owner = json!({"id":"1","roles":["owner"],"grantedToV2":{"user":{"displayName":"Owner"}}});
    assert_eq!(describe(&owner, true).unwrap()["revoke"], false);
    assert_eq!(describe(&owner, true).unwrap()["change"], false);
}

#[test]
fn wrong_drive_replacement_and_untrusted_pagination_stop_before_writing() {
    assert!(
        exchange(
            json!({"action":"create","scope":"anonymous","role":"read"}),
            vec![get(DRIVE, json!({"id":"other","driveType":"business"}))]
        )
        .is_err()
    );
    assert!(
        exchange(
            json!({"action":"create","scope":"anonymous","role":"read"}),
            vec![
                get(DRIVE, drive("personal")),
                get(ITEM, json!({"id":"replacement"}))
            ]
        )
        .is_err()
    );
    for next in [
        "https://example.invalid/permissions",
        "https://graph.microsoft.com/v1.0/me/drive/root",
    ] {
        assert!(
            exchange(
                json!({"action":"list"}),
                vec![
                    get(DRIVE, drive("personal")),
                    get(PERMISSIONS, json!({"value":[],"@odata.nextLink":next}))
                ]
            )
            .is_err()
        );
    }
}

#[test]
fn block_unsynced_changes_and_pending_parent_moves() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Database::new(tmp.path().join("db"));
    db.init().unwrap();
    db.upsert_metadata(&MetadataEntry::new_dir("folder", "/folder", 1, "etag"))
        .unwrap();
    assert_eq!(synced_id(&db, "/folder").unwrap(), "folder");
    let path = "/folder/child";
    db.upsert_metadata(&MetadataEntry::new_file("child", path, 0, 1, "etag"))
        .unwrap();
    for state in [
        FileState::Dirty,
        FileState::Writing,
        FileState::Uploading,
        FileState::Conflict,
        FileState::Error,
        FileState::LocalOnly,
    ] {
        db.mark_state("child", state).unwrap();
        assert!(synced_id(&db, path).is_err());
    }
    db.mark_state("child", FileState::OnlineOnly).unwrap();
    db.move_subtree_and_queue("folder", "/moved").unwrap();
    for invalid in [
        "/moved/child",
        "/",
        "/moved/../child",
        "/moved/child ",
        "",
        "relative",
    ] {
        assert!(synced_id(&db, invalid).is_err());
    }
}

#[test]
fn business_unknown_inheritance_never_enables_edit_or_revoke() {
    let direct =
        json!({"id":"grant","roles":["read"],"grantedToV2":{"user":{"email":"a@example.invalid"}}});
    for kind in ["business", "documentLibrary"] {
        let steps = || {
            vec![
                get(DRIVE, drive(kind)),
                get(PERMISSIONS, json!({"value":[direct,link()]})),
                get(ITEM, item()),
            ]
        };
        let list = exchange(json!({"action":"list"}), steps()).unwrap();
        for row in list["permissions"].as_array().unwrap() {
            assert_eq!(row["change"], false);
            assert_eq!(row["revoke"], false);
            assert_eq!(row["inherited"], Value::Null);
            for command in [
                json!({"action":"change","key":row["key"],"role":"write"}),
                json!({"action":"revoke","key":row["key"]}),
            ] {
                assert_eq!(
                    exchange(command, steps()).unwrap_err().to_string(),
                    "unsupported_share"
                );
            }
        }
    }
}
