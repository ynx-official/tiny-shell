use super::*;
use crate::session::config::TempWorkspace;
fn temp() -> anyhow::Result<TempWorkspace> {
    TempWorkspace::initialize_in(std::env::temp_dir().join("tiny-shell-workspace-security"))
}

#[test]
fn selected_directory_is_local_persistent_and_cannot_expose_the_profile() -> anyhow::Result<()> {
    let tmp = temp()?;
    let profile = tmp.path().join("profile");
    let data = tmp.path().join("chosen");
    std::fs::create_dir_all(profile.join("mcp"))?;
    std::fs::create_dir_all(&data)?;
    let root = select(&profile, Some(data.clone())).unwrap();
    assert_eq!(load(&profile).unwrap().id, root.id);
    for path in [tmp.path().to_owned(), profile.clone(), profile.join("mcp")] {
        assert!(select(&profile, Some(path)).is_err());
    }
    let next = select(&profile, Some(data.clone())).unwrap();
    assert_ne!(root.generation, next.generation);
    assert_eq!(root.id, next.id);
    std::fs::rename(&data, tmp.path().join("old"))?;
    std::fs::create_dir(&data)?;
    assert!(root.directory("").is_err());
    assert!(load(&profile).is_err());
    Ok(())
}

#[test]
fn local_inputs_cannot_follow_links_or_clobber_a_new_file() -> anyhow::Result<()> {
    let tmp = temp()?;
    let profile = tmp.path().join("profile");
    let data = tmp.path().join("chosen");
    std::fs::create_dir_all(profile.join("mcp"))?;
    std::fs::create_dir_all(&data)?;
    let root = select(&profile, Some(data.clone())).unwrap();
    let foreign = tmp.path().join("other");
    std::fs::write(&foreign, b"outside")?;
    std::fs::hard_link(&foreign, data.join("link"))?;
    assert!(root.input("link").is_err());
    assert!(root.input("../other").is_err());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&foreign, data.join("symlink"))?;
        std::os::unix::fs::symlink(tmp.path(), data.join("redirect"))?;
        assert!(root.input("symlink").is_err());
        assert!(root.input("redirect/other").is_err());
        assert!(root.stage("redirect/changed").is_err());
    }
    let (writer, file) = root.stage("new").unwrap();
    drop(file);
    std::fs::write(data.join("new"), b"unexpected")?;
    assert!(writer.publish(false).is_err());
    assert_eq!(std::fs::read(data.join("new"))?, b"unexpected");
    assert_eq!(std::fs::read(foreign)?, b"outside");
    Ok(())
}
