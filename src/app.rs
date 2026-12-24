//! Dubsar as a program of its own: a real window instead of a browser, and a double click is enough to start.
use crate::config::Config;
use crate::{index, setup, ui};
use anyhow::Result;
use std::path::{Path, PathBuf};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::{Theme, WindowBuilder};
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

const NIGHT: (u8, u8, u8, u8) = (6, 8, 17, 255);

/// Whether somebody clicked the program instead of typing its name: then the console is ours alone.
pub fn was_clicked() -> bool {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
            fn FreeConsole() -> i32;
        }
        let mut list = [0; 2];
        // SAFETY: the list has room for the two numbers it is said to have.
        let alone = unsafe { GetConsoleProcessList(list.as_mut_ptr(), 2) } == 1;
        if alone {
            // SAFETY: takes nothing and only closes the empty console.
            unsafe { FreeConsole() };
        }
        alone
    }
    #[cfg(not(windows))]
    false
}

fn last_path() -> Result<PathBuf> {
    Ok(setup::data_dir()?.join("last.txt"))
}

/// The project that was open last, otherwise the one that is chosen now.
pub fn start(ask: bool) -> Result<()> {
    let last = std::fs::read_to_string(last_path()?).ok();
    let last = last.map(PathBuf::from).filter(|p| !ask && p.is_file());
    let config_path = match last {
        Some(p) => p,
        None => match choose()? {
            Some(p) => p,
            None => return Ok(()),
        },
    };
    show(&config_path)
}

fn choose() -> Result<Option<PathBuf>> {
    let Some(dir) = rfd::FileDialog::new()
        .set_title("Dubsar: choose the folder of your project")
        .pick_folder()
    else {
        return Ok(None);
    };
    let file = dir.join("dubsar.toml");
    if file.is_file() {
        return Ok(Some(file));
    }
    let file = setup::init(&dir)?;
    let config = Config::load(&file)?;
    index::refresh(&config, &mut index::open(&config.database)?)?;
    Ok(Some(file))
}

/// Tells about an error where there is no console to write it to.
pub fn complain(e: &anyhow::Error) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Dubsar")
        .set_description(format!("{e:#}"))
        .show();
}

/// Opens the window and stays until it is closed.
pub fn show(config_path: &Path) -> Result<()> {
    let config_path = std::path::absolute(config_path)?;
    let config = Config::load(&config_path)?;
    let address = ui::address(&config, &config_path)?;
    let data = setup::data_dir()?;
    std::fs::create_dir_all(&data)?;
    std::fs::write(last_path()?, config_path.to_string_lossy().as_bytes())?;

    let events = EventLoop::new();
    let project = config_path.parent().and_then(Path::file_name);
    let title = project.map_or("Dubsar".into(), |p| {
        format!("Dubsar, {}", p.to_string_lossy())
    });
    let window = WindowBuilder::new()
        .with_title(title)
        .with_inner_size(LogicalSize::new(1500.0, 940.0))
        .with_min_inner_size(LogicalSize::new(420.0, 420.0))
        .with_theme(Some(Theme::Dark))
        .with_background_color(NIGHT);
    #[cfg(windows)]
    let window = {
        use tao::platform::windows::IconExtWindows;
        window.with_window_icon(tao::window::Icon::from_resource(1, None).ok())
    };
    let window = window.build(&events)?;
    let mut context = WebContext::new(Some(data.join("window")));
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_background_color(NIGHT)
        .with_url(&address)
        .with_clipboard(true)
        .with_devtools(false)
        .with_navigation_handler(|to| to.starts_with("http://127.0.0.1:"))
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .build(&window);
    let view = match view {
        Ok(v) => v,
        // An old Windows without WebView2 still has a browser.
        Err(_) if ui::in_browser(&address) => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    events.run(move |event, _, flow| {
        let _ = (&view, &window);
        *flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            *flow = ControlFlow::Exit;
        }
    })
}
