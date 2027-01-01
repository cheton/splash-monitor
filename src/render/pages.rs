//! Interactive pages. The legacy single-frame layout is used by `--once`.

use super::{draw_box, full, plot_history, sparkline, Frame, Grid};
use crate::status::num_gib;
use crate::theme::{Color, Theme};

pub fn render_page(
    frame: &Frame<'_>,
    color: bool,
    theme: &Theme,
    cols: usize,
    rows: usize,
    page: usize,
) -> String {
    let mut grid = Grid::new(cols, rows);
    let source = if frame.view.gateway {
        "GATEWAY"
    } else {
        "SPLASH"
    };
    let (status, status_color) = if !frame.view.online {
        ("OFFLINE", theme.critical)
    } else if frame.view.scope.active.is_some_and(|active| active > 0) {
        ("RUNNING", theme.good)
    } else if frame.view.scope.active == Some(0) && frame.view.scope.queued == Some(0) {
        if frame.view.released == "true" {
            ("STANDBY", theme.good)
        } else {
            ("IDLE", theme.good)
        }
    } else {
        ("ONLINE", theme.good)
    };
    let title = if cols >= 48 {
        "SPLASH MONITOR  |  "
    } else {
        ""
    };
    grid.at(
        2,
        1,
        Some(status_color),
        &format!("{title}[{source}] {status}"),
        cols,
    );
    if cols >= 66 {
        let cadence = format!("{}s refresh", frame.interval);
        grid.at(
            cols - cadence.len(),
            1,
            Some(theme.muted),
            &cadence,
            cadence.len(),
        );
    }

    let mut x = 2;
    for (index, label) in ["Overview", "Engine", "Local"].iter().enumerate() {
        let label = if cols < 34 { &label[..1] } else { label };
        let (tab, shade) = if page == index {
            (format!("[{} {label}]", index + 1), theme.title)
        } else {
            (format!(" {} {label} ", index + 1), theme.muted)
        };
        grid.at(x, 2, Some(shade), &tab, tab.len());
        x += tab.len() + 1;
    }

    let w = cols.saturating_sub(2);
    let h = rows.saturating_sub(4);
    if w >= 8 && h >= 3 {
        match page {
            1 => engine(&mut grid, frame, theme, w, h),
            2 => local(&mut grid, frame, theme, w, h),
            _ => overview(&mut grid, frame, theme, w, h),
        }
    }
    if rows >= 3 {
        let help = if cols >= 46 {
            "q: quit  |  1–3: select  |  Tab/Shift+Tab: switch"
        } else {
            "q: quit  |  1–3: select"
        };
        grid.at(2, rows, Some(theme.hint), help, w);
    }
    grid.emit(color)
}

fn overview(grid: &mut Grid, frame: &Frame<'_>, theme: &Theme, w: usize, h: usize) {
    let view = frame.view;
    let scope = &view.scope;
    let title = if view.gateway {
        "[GATEWAY] INFERENCE"
    } else {
        "[SPLASH] INFERENCE"
    };
    let mut panel = Panel::new(grid, theme, 4, w, h.min(11), title);
    if !view.online {
        panel.line(theme.muted, "Inference endpoint unavailable");
        return;
    }
    if !view.gateway {
        panel.line(theme.text, &format!("Model: {}", view.model));
    }
    panel.line(
        theme.text,
        &if view.gateway || w < 46 {
            format!(
                "Active {} | Queued {}",
                count(scope.active),
                count(scope.queued)
            )
        } else {
            format!(
                "Active {} | Prefill {} | Decode {} | Queued {}",
                count(scope.active),
                count(scope.prefill),
                count(scope.decode),
                count(scope.queued)
            )
        },
    );
    if !view.gateway && w < 46 {
        panel.line(
            theme.text,
            &format!(
                "Prefill {} | Decode {}",
                count(scope.prefill),
                count(scope.decode)
            ),
        );
    }
    let decode = if view.decode_tokens_total.is_none() {
        "Decode interval unavailable".to_string()
    } else if let Some(rate) = frame.rates.output_tok {
        format!("Decode interval {rate:.1} tok/s")
    } else {
        "Decode interval: waiting for samples".to_string()
    };
    panel.line(theme.graph, &decode);
    panel.line(
        theme.text,
        &format!("Prefill avg {} tok/s", frame.display.prefill_tps),
    );
    if view.gateway {
        panel.line(
            theme.text,
            &format!("Decode avg {} tok/s", frame.display.decode_rate),
        );
        panel.line(theme.muted, "TTFT and decode gap unavailable");
    } else if w >= 53 {
        panel.line(
            theme.text,
            &format!(
                "TTFT p95 {} ms | Decode gap p95 {} ms",
                frame.display.ttft_p95, frame.display.gap_p95
            ),
        );
    } else {
        panel.line(
            theme.text,
            &format!("TTFT p95 {} ms", frame.display.ttft_p95),
        );
        panel.line(
            theme.text,
            &format!("Decode gap p95 {} ms", frame.display.gap_p95),
        );
    }
    let memory = if view.gateway {
        "Model memory"
    } else {
        "Metal"
    };
    panel.line(
        theme.good,
        &format!(
            "{memory} {}/{} GiB",
            gib(scope.metal_current),
            gib(scope.metal_limit)
        ),
    );
    if !view.gateway {
        panel.line(
            theme.data,
            &format!(
                "Cache hits {} | Restores {}",
                count(view.cache_hits),
                count(view.disk_restores)
            ),
        );
        panel.line(
            frame.thermal_color(theme),
            &format!("Thermal {}", view.thermal_state),
        );
    }
    let graph_h = h.saturating_sub(12);
    if graph_h >= 3 {
        draw_box(grid, theme, 2, 16, w, graph_h, "Decode history (tok/s)");
        if view.decode_tokens_total.is_none() {
            grid.at(4, 17, Some(theme.muted), "Counter unavailable", w - 4);
        } else {
            plot_history(
                grid,
                4,
                17,
                w - 4,
                graph_h - 2,
                &frame.state.output_history,
                0.0,
                theme.graph_ramp,
            );
        }
    }
}

fn engine(grid: &mut Grid, frame: &Frame<'_>, theme: &Theme, w: usize, h: usize) {
    if !frame.view.online {
        Panel::new(grid, theme, 4, w, h.min(4), "[SPLASH] ENGINE")
            .line(theme.muted, "Inference endpoint unavailable");
        return;
    }
    if frame.view.gateway {
        gateway_engine(grid, frame, theme, w, h);
        return;
    }
    let view = frame.view;
    let scope = &view.scope;
    let cache_h = if h >= 19 { 10 } else { h.min(8) };
    let mut cache = Panel::new(grid, theme, 4, w, cache_h, "[SPLASH] CACHE / KV SPILL");
    cache.rate(
        theme.data,
        "Read",
        frame.rates.cache_read_mib,
        &frame.state.cache_read_history,
        view.disk_read_total.is_some(),
    );
    cache.rate(
        theme.hot,
        "Write",
        frame.rates.cache_write_mib,
        &frame.state.cache_write_history,
        view.disk_written_total.is_some(),
    );
    cache.line(
        theme.text,
        &format!(
            "Hits {} | Restores {} | Hit tokens {}",
            count(view.cache_hits),
            count(view.disk_restores),
            count(view.disk_hit_tokens)
        ),
    );
    cache.line(
        theme.text,
        &format!(
            "KV spill {} GiB | Requests {}",
            gib(scope.spill_bytes),
            count(scope.spill_requests)
        ),
    );
    cache.line(
        theme.text,
        &format!(
            "Cache {}/{} GiB | Pending writes {}",
            gib(scope.cache_used),
            gib(scope.cache_limit),
            count(view.cache_write_wait)
        ),
    );
    cache.line(
        theme.muted,
        &format!(
            "Persistent {} | Writes gated {}",
            view.cache_persistent, view.cache_writes_gated
        ),
    );
    cache.line(
        theme.muted,
        &format!(
            "Transferred R {} / W {} GiB",
            frame.display.disk_read_gib, frame.display.disk_written_gib
        ),
    );

    let memory_y = 5 + cache_h;
    let mut memory = Panel::new(
        grid,
        theme,
        memory_y,
        w,
        h.saturating_sub(cache_h + 1).min(8),
        "[SPLASH] MEMORY / CONFIG",
    );
    memory.line(
        theme.text,
        &format!(
            "Metal {}/{} GiB | Weights released {}",
            gib(scope.metal_current),
            gib(scope.metal_limit),
            view.released
        ),
    );
    memory.line(
        theme.text,
        &format!(
            "Context {} | RAM bound {}",
            count(scope.context),
            count(scope.resident)
        ),
    );
    memory.line(
        theme.text,
        &format!(
            "Spilled bound {} | KV cap {}",
            count(scope.spilled_bound),
            count(scope.kv_capacity)
        ),
    );
    memory.line(
        theme.muted,
        &format!(
            "Headroom {} GiB | Denied reservations {}",
            frame.display.memory_headroom_gib,
            count(view.denied_reservations)
        ),
    );
}

fn gateway_engine(grid: &mut Grid, frame: &Frame<'_>, theme: &Theme, w: usize, h: usize) {
    let scope = &frame.view.scope;
    let mut requests = Panel::new(grid, theme, 4, w, h.min(5), "[GATEWAY] MODEL REQUESTS");
    if let Some(model) = &scope.active_model {
        requests.line(theme.text, &format!("Active model: {model}"));
        requests.line(
            theme.text,
            &format!(
                "Prefill {} | Decode {}",
                count(scope.model_prefill),
                count(scope.model_decode)
            ),
        );
    } else {
        requests.line(theme.muted, "No identified active model");
    }
    if h < 9 {
        return;
    }
    let mut cache = Panel::new(grid, theme, 10, w, (h - 6).min(7), "[GATEWAY] MODEL CACHE");
    if let Some(model) = &scope.cache_model {
        cache.line(theme.text, &format!("Cache model: {model}"));
        cache.line(
            theme.data,
            &format!(
                "Hits {} | Restores {}",
                count(frame.view.cache_hits),
                count(frame.view.disk_restores)
            ),
        );
        cache.line(
            theme.text,
            &format!("Disk hit tokens {}", count(frame.view.disk_hit_tokens)),
        );
        cache.line(
            theme.text,
            &format!(
                "Cache {}/{} GiB",
                gib(scope.cache_used),
                gib(scope.cache_limit)
            ),
        );
    } else {
        cache.line(theme.muted, "No identified cache model");
    }
    cache.line(theme.muted, "KV spill and cache I/O unavailable");
}

fn local(grid: &mut Grid, frame: &Frame<'_>, theme: &Theme, w: usize, h: usize) {
    if w >= 100 && h >= 15 {
        let right = w / 2;
        let left = w - right - 1;
        full::render_hardware(grid, frame, theme, 2, 4, left, left - 4, h);
        full::render_local_memory(grid, frame, theme, 3 + left, 4, right, h - 7);
        full::render_disk_io(grid, frame, theme, 3 + left, 5 + h - 7, right);
    } else if w >= 68 && h >= 16 {
        let right = w / 2;
        let left = w - right - 1;
        let memory_h = 8.max(h / 3);
        let hardware_h = h - memory_h - 1;
        full::render_hardware(grid, frame, theme, 2, 4, w, w - 4, hardware_h);
        full::render_local_memory(grid, frame, theme, 2, 5 + hardware_h, left, memory_h);
        full::render_disk_io(grid, frame, theme, 3 + left, 5 + hardware_h, right);
    } else if w >= 34 && h >= 23 {
        let hardware_h = h - 16;
        full::render_hardware(grid, frame, theme, 2, 4, w, w - 4, hardware_h);
        full::render_local_memory(grid, frame, theme, 2, 5 + hardware_h, w, 8);
        full::render_disk_io(grid, frame, theme, 2, 14 + hardware_h, w);
    } else {
        let disk_h = h.min(6);
        if w >= 26 && disk_h == 6 {
            full::render_disk_io(grid, frame, theme, 2, 4, w);
        } else {
            let mut disk = Panel::new(grid, theme, 4, w, disk_h, "[LOCAL] DISK I/O");
            disk.line(
                theme.data,
                &format!(
                    "Read {} MiB/s",
                    Frame::rate_text(frame.rates.volume_read_mib)
                ),
            );
            disk.line(
                theme.hot,
                &format!(
                    "Write {} MiB/s",
                    Frame::rate_text(frame.rates.volume_write_mib)
                ),
            );
        }
        let mut summary = Panel::new(
            grid,
            theme,
            5 + disk_h,
            w,
            h.saturating_sub(disk_h + 1),
            "[LOCAL] SYSTEM",
        );
        summary.line(
            theme.text,
            &format!(
                "CPU {}% | GPU {}%",
                frame.cpu_percent_text(),
                frame.gpu_percent_text()
            ),
        );
        summary.line(
            theme.text,
            &format!(
                "CPU {}°C | GPU {}°C",
                frame.cpu_temp_text(),
                frame.gpu_temp_text()
            ),
        );
        summary.line(
            frame.pressure_color(theme),
            &format!("Pressure {}", frame.pressure_text()),
        );
        summary.line(
            theme.text,
            &format!("Swap used {} GiB", frame.swap_used_gib()),
        );
    }
}

struct Panel<'a> {
    grid: &'a mut Grid,
    row: usize,
    end: usize,
    width: usize,
}

impl<'a> Panel<'a> {
    fn new(grid: &'a mut Grid, theme: &Theme, y: usize, w: usize, h: usize, title: &str) -> Self {
        draw_box(grid, theme, 2, y, w, h, title);
        Self {
            grid,
            row: y + 1,
            end: y + h.saturating_sub(1),
            width: w - 4,
        }
    }

    fn line(&mut self, color: Color, text: &str) {
        if self.row < self.end {
            self.grid.at(4, self.row, Some(color), text, self.width);
            self.row += 1;
        }
    }

    fn rate(
        &mut self,
        color: Color,
        label: &str,
        rate: Option<f64>,
        history: &std::collections::VecDeque<f64>,
        counter_available: bool,
    ) {
        let y = self.row;
        let text = match rate {
            Some(value) => format!("{label} {value:.2} MiB/s"),
            None if counter_available => format!("{label} -- MiB/s (waiting for samples)"),
            None => format!("{label} unavailable"),
        };
        self.line(color, &text);
        if self.row > y && rate.is_some() {
            let offset = 24.max(text.len() + 1);
            sparkline(
                self.grid,
                4 + offset,
                y,
                self.width.saturating_sub(offset),
                history,
                color,
            );
        }
    }
}

fn count(value: Option<u64>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "--".to_string())
}

fn gib(value: Option<u64>) -> String {
    value.map(num_gib).unwrap_or_else(|| "--".to_string())
}
