use std::collections::HashMap;
use std::time::Instant;

use iced::{Font, Size, Theme};
use iced_test::core::renderer::Headless as _;
use iced_test::core::{self, mouse};
use iced_test::renderer::Renderer;
use iced_test::runtime::{UserInterface, user_interface};
use nc_client::view::{ItemViewCache, thread_view, thread_view_cached};
use spike_iced::app::{Message, SpikeApp};
use spike_iced::fixture::build_thread_fixture;
use spike_iced::virtual_list::RenderMode;

fn rss_mb() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb: f64 = rest.split_whitespace().next()?.parse().ok()?;
                return Some(kb / 1024.0);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        let out = std::process::Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &pid])
            .output()
            .ok()?;
        let kb: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
        Some(kb / 1024.0)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

fn new_headless_renderer(backend: Option<&str>) -> Renderer {
    iced_test::futures::futures::executor::block_on(Renderer::new(
        Font::DEFAULT,
        core::Pixels(14.0),
        backend,
    ))
    .expect("create headless renderer")
}

fn bench_frame(
    app: &SpikeApp,
    size: Size,
    cache: user_interface::Cache,
    renderer: &mut Renderer,
    theme: &Theme,
) -> (f64, f64, user_interface::Cache) {
    let t_layout = Instant::now();
    let mut ui = UserInterface::build(app.view(), size, cache, renderer);
    let layout_ms = t_layout.elapsed().as_secs_f64() * 1000.0;

    let base = core::theme::Base::base(theme);
    let t_draw = Instant::now();
    ui.draw(
        renderer,
        theme,
        &core::renderer::Style {
            text_color: base.text_color,
        },
        mouse::Cursor::Unavailable,
    );
    let draw_ms = t_draw.elapsed().as_secs_f64() * 1000.0;
    let next_cache = ui.into_cache();
    (layout_ms, draw_ms, next_cache)
}

fn run_bench(cli_backend: Option<String>) {
    let backend = cli_backend.or_else(|| std::env::var("ICED_TEST_BACKEND").ok());
    println!("=== nix3code Iced 0.14 Spike Benchmark ===");
    println!(
        "platform={} arch={} backend={}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        backend.as_deref().unwrap_or("default")
    );
    if let Some(mb) = rss_mb() {
        println!("rss_baseline_mb={mb:.1}");
    }

    // 1. Separate nc-client core costs (Client::thread clone + Hub::thread thread_view rebuild)
    for count in [100usize, 1_000, 10_000] {
        let (shell, detail) = build_thread_fixture(count);
        let iters = if count >= 10_000 { 5 } else { 20 };

        let t0 = Instant::now();
        let mut last_clone = None;
        for _ in 0..iters {
            last_clone = Some(detail.clone());
        }
        let clone_ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        std::hint::black_box(last_clone);

        let t1 = Instant::now();
        let mut last_view = None;
        for _ in 0..iters {
            let cloned = detail.clone();
            last_view = Some(thread_view(
                cloned,
                Some(&shell),
                "h1",
                "max-framework",
                None,
            ));
        }
        let view_ms = t1.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        let pure_view_ms = (view_ms - clone_ms).max(0.0);

        // Compare against new cached SharedThreadView (warm cache + streaming tail delta)
        let mut cache = ItemViewCache::default();
        let mut live = HashMap::new();
        let tail_id = detail.items.last().map(|i| i.id.clone()).unwrap_or_default();
        // Warm cache once
        let _ = thread_view_cached(
            &detail,
            &live,
            &mut cache,
            Some(&shell),
            "h1",
            "max-framework",
            None,
        );
        let t2 = Instant::now();
        let mut last_shared = None;
        for step in 0..iters {
            live.insert(tail_id.clone(), format!(" tok{step}"));
            last_shared = Some(thread_view_cached(
                &detail,
                &live,
                &mut cache,
                Some(&shell),
                "h1",
                "max-framework",
                None,
            ));
        }
        let cached_shared_ms = t2.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        std::hint::black_box(last_shared);

        println!(
            "core items={count:5} | uncached(clone={clone_ms:6.2}ms view={pure_view_ms:6.2}ms total={view_ms:6.2}ms) | cached_shared={cached_shared_ms:6.3}ms"
        );
        std::hint::black_box(last_view);
    }

    // 2. Build 10k ThreadView once and initialize ONE persistent headless Renderer
    let (shell, detail) = build_thread_fixture(10_000);
    let view = thread_view(detail, Some(&shell), "h1", "max-framework", None);
    if let Some(mb) = rss_mb() {
        println!("rss_after_10k_thread_view_mb={mb:.1}");
    }

    let t_init = Instant::now();
    let mut renderer = new_headless_renderer(backend.as_deref());
    let init_ms = t_init.elapsed().as_secs_f64() * 1000.0;
    println!(
        "renderer_init_ms={init_ms:.2} renderer_name={}",
        renderer.name()
    );

    let size = Size::new(1280.0, 800.0);
    let theme = Theme::Dark;

    // 3. Steady-state Virtualized 10,000-item frames (50 streaming ticks + 1 full pixel readback)
    let mut virt = SpikeApp::new(view.clone(), RenderMode::Virtualized);
    let mut cache = user_interface::Cache::default();
    let (first_layout, first_draw, next_cache) =
        bench_frame(&virt, size, cache, &mut renderer, &theme);
    cache = next_cache;

    let mut sum_update = 0.0;
    let mut sum_layout = 0.0;
    let mut sum_draw = 0.0;
    for i in 0..50 {
        let tu = Instant::now();
        let _ = virt.update(Message::StreamDelta(format!(" tok{i}")));
        sum_update += tu.elapsed().as_secs_f64() * 1000.0;
        let (l, d, c) = bench_frame(&virt, size, cache, &mut renderer, &theme);
        sum_layout += l;
        sum_draw += d;
        cache = c;
    }
    let t_pix = Instant::now();
    let rgba = renderer.screenshot(
        Size::new(1280, 800),
        1.0,
        core::theme::Base::base(&theme).background_color,
    );
    let pix_ms = t_pix.elapsed().as_secs_f64() * 1000.0;
    std::hint::black_box(&rgba);

    let (vs, ve, _, _) = virt.timeline.visible_window();
    println!(
        "iced_virtualized_10k | visible={}/10000 | first(layout={first_layout:.2}ms draw={first_draw:.2}ms) | steady_50_avg(update={:.2}ms layout={:.2}ms draw={:.2}ms total={:.2}ms) | raster_1280x800={pix_ms:.2}ms",
        ve - vs,
        sum_update / 50.0,
        sum_layout / 50.0,
        sum_draw / 50.0,
        (sum_update + sum_layout + sum_draw) / 50.0
    );
    if let Some(mb) = rss_mb() {
        println!("rss_after_virtualized_10k_mb={mb:.1}");
    }

    // 4. Verify scroll anchoring while reading older history during 50 streaming ticks
    virt.timeline
        .set_scroll(virt.timeline.max_scroll() * 0.4, 620.0, &virt.thread.items);
    let anchor_before = virt.timeline.anchor.clone();
    let y_before = virt.timeline.scroll_y;
    for i in 0..50 {
        let _ = virt.update(Message::StreamDelta(format!("\nstreamed tail line {i}")));
        let (_, _, c) = bench_frame(&virt, size, cache, &mut renderer, &theme);
        cache = c;
    }
    assert!(!virt.timeline.at_bottom);
    assert_eq!(virt.timeline.anchor, anchor_before);
    assert!((virt.timeline.scroll_y - y_before).abs() < 0.01);
    println!(
        "scroll_anchor_check | preserved=true anchor={:?} drift={:.4}px",
        virt.timeline.anchor,
        (virt.timeline.scroll_y - y_before).abs()
    );

    // 4b. Scroll sweep across 50 distinct positions (0%..100%) of the 10,000-item timeline
    let max_y = virt.timeline.max_scroll();
    let mut sweep_layout = 0.0;
    let mut sweep_draw = 0.0;
    let mut sweep_max = 0.0_f64;
    for i in 0..50 {
        let y = max_y * (i as f32 / 49.0);
        virt.timeline.set_scroll(y, 620.0, &virt.thread.items);
        let (l, d, c) = bench_frame(&virt, size, cache, &mut renderer, &theme);
        sweep_layout += l;
        sweep_draw += d;
        sweep_max = sweep_max.max(l + d);
        cache = c;
    }
    println!(
        "iced_virtualized_scroll_sweep_50 | avg(layout={:.2}ms draw={:.2}ms total={:.2}ms) | max_frame={sweep_max:.2}ms",
        sweep_layout / 50.0,
        sweep_draw / 50.0,
        (sweep_layout + sweep_draw) / 50.0
    );

    // 5. Compare against Naive 10,000-item Column (5 frames avg) to quantify virtualization win
    let naive = SpikeApp::new(view, RenderMode::Naive);
    let mut naive_cache = user_interface::Cache::default();
    let (nl0, nd0, nc0) = bench_frame(&naive, size, naive_cache, &mut renderer, &theme);
    naive_cache = nc0;
    let mut n_layout = 0.0;
    let mut n_draw = 0.0;
    for _ in 0..5 {
        let (l, d, c) = bench_frame(&naive, size, naive_cache, &mut renderer, &theme);
        n_layout += l;
        n_draw += d;
        naive_cache = c;
    }
    println!(
        "iced_naive_10k       | visible=10000/10000 | first(layout={nl0:.2}ms draw={nd0:.2}ms) | steady_5_avg(layout={:.2}ms draw={:.2}ms total={:.2}ms)",
        n_layout / 5.0,
        n_draw / 5.0,
        (n_layout + n_draw) / 5.0
    );
    if let Some(mb) = rss_mb() {
        println!("rss_after_naive_10k_mb={mb:.1}");
    }
}

fn main() -> iced::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--bench") {
        let cli_backend = args
            .windows(2)
            .find(|w| w[0] == "--backend")
            .map(|w| w[1].clone());
        run_bench(cli_backend);
        return Ok(());
    }
    iced::application(
        || {
            let (shell, detail) = build_thread_fixture(10_000);
            let view = thread_view(detail, Some(&shell), "h1", "local", None);
            (
                SpikeApp::new(view, RenderMode::Virtualized),
                iced::Task::none(),
            )
        },
        SpikeApp::update,
        SpikeApp::view,
    )
    .title("nix3code Iced Spike (10k timeline)")
    .theme(Theme::Dark)
    .run()
}
