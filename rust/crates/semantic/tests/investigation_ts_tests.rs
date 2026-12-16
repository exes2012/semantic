use std::fs;
use std::path::Path;
use std::time::Instant;

use serde_json::json;

use semantic::format::render_compact;
use semantic::hub::Hub;
use semantic::investigate::{DefKind, FactIndex, OccKind};
use semantic::types::AgentResultExt;

fn create_ts_project_fixture(root: &Path) {
    fs::create_dir_all(root.join("src/app")).unwrap();
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(root.join("dist")).unwrap();
    fs::create_dir_all(root.join("build")).unwrap();
    fs::create_dir_all(root.join("out")).unwrap();
    fs::create_dir_all(root.join(".angular/cache")).unwrap();
    fs::create_dir_all(root.join("coverage")).unwrap();

    fs::write(
        root.join("package.json"),
        r#"{"name":"ts-demo","dependencies":{"@angular/core":"^19.0.0","typescript":"^5.7.0"}}"#,
    )
    .unwrap();

    // Ignored dirs & files
    fs::write(
        root.join("node_modules/pkg/index.js"),
        "export function ignoredNodeModules() {}",
    )
    .unwrap();
    fs::write(
        root.join("dist/bundle.js"),
        "export function ignoredDist() {}",
    )
    .unwrap();
    fs::write(
        root.join("build/app.js"),
        "export function ignoredBuild() {}",
    )
    .unwrap();
    fs::write(
        root.join("out/app.js"),
        "export function ignoredOut() {}",
    )
    .unwrap();
    fs::write(
        root.join(".angular/cache/gen.ts"),
        "export function ignoredAngular() {}",
    )
    .unwrap();
    fs::write(
        root.join("coverage/report.js"),
        "export function ignoredCoverage() {}",
    )
    .unwrap();
    fs::write(
        root.join("src/vendor.min.js"),
        "function ignoredMinified() {}",
    )
    .unwrap();
    fs::write(
        root.join("src/types.d.ts"),
        "export declare function ignoredDecl(): void;",
    )
    .unwrap();
    let big_body = format!("export const BIG = '{}';\n", "a".repeat(1_050_000));
    fs::write(root.join("src/huge.ts"), big_body).unwrap();

    // Module 1: helpers + types + consts
    fs::write(
        root.join("src/app/helpers.ts"),
        r#"export enum SyncState {
  Idle = 0,
  Running = 1,
}

export interface SyncConfig {
  endpoint: string;
  retries: number;
}

export type SyncId = string;

export const DEFAULT_TIMEOUT_MS = 5000;
const INTERNAL_TAG = "sync_v2_tag";
export const LONG_EXPORTED_LABEL = "this_is_a_very_long_exported_constant_string_exceeding_sixty_characters_total";

export const normalizePayload = (raw: string): string => {
  return raw.trim();
};

export function dispatchSync(tag: string): string {
  const clean = normalizePayload(tag);
  return `${INTERNAL_TAG}:${clean}`;
}
"#,
    )
    .unwrap();

    // Module 2: service class calling another module's exported function
    fs::write(
        root.join("src/app/order.service.ts"),
        r#"import { DEFAULT_TIMEOUT_MS, dispatchSync } from './helpers';

export class OrderService {
  private lastTimeout: number = DEFAULT_TIMEOUT_MS;

  submitOrder(payload: string): string {
    this.lastTimeout = DEFAULT_TIMEOUT_MS;
    return dispatchSync(payload);
  }
}
"#,
    )
    .unwrap();

    // Module 3: Angular-like component with @Component, @Input field, constructor-injected service, reads/writes
    fs::write(
        root.join("src/app/order-card.component.ts"),
        r#"import { Component, Input } from '@angular/core';
import { OrderService } from './order.service';

@Component({
  selector: 'app-order-card',
  templateUrl: './order-card.component.html',
})
export class OrderCardComponent {
  @Input() orderTitle: string = '';
  @Input({ required: true }) count!: number;
  status: string = 'idle';

  constructor(private readonly orders: OrderService) {}

  onSave(): void {
    this.status = 'saving';
    const current = this.orderTitle;
    this.count++;
    const result = this.orders.submitOrder(current);
    this.status = result;
  }

  readOptionA(obj: Record<string, any>, params: { mode: string }, map: Map<string, string>): string {
    console.log('reading option A');
    const a = obj["startLine"];
    const nested = obj["arguments"];
    const b = nested["depth"];
    const c = map.get("sharedKey");
    const m = params.mode;
    if (!a) {
      throw new Error('missing');
    }
    return `${a}:${b}:${c}:${m}`;
  }

  readOptionB(obj: Record<string, any>, map: Map<string, string>): string {
    const a = obj["startLine"];
    const c = map.get("sharedKey");
    return `${a}:${c}`;
  }
}
"#,
    )
    .unwrap();

    // Module 4: .mjs script with async functions, await, throw, return, arrow callback, trivial calls
    fs::write(
        root.join("scripts/worker.mjs"),
        r#"export async function runBatch(items, client) {
  console.log('starting batch', items.length);
  const ids = items.map((x) => String(x));
  const payload = JSON.stringify({ ids });
  if (ids.length === 0) {
    throw new Error('empty batch');
  }
  const resp = await client.send(payload);
  for (const id of ids) {
    if (id === 'skip') {
      continue;
    }
    await client.ack(id);
  }
  const mapped = items.filter((item) => item.enabled).map((item) => client.transform(item));
  if (resp.ok) {
    return mapped.length;
  }
  return 0;
}
"#,
    )
    .unwrap();

    // Additional extensions to verify walker coverage
    fs::write(root.join("src/widget.tsx"), "export const Widget = () => null;\n").unwrap();
    fs::write(root.join("src/legacy.js"), "export function legacyInit() { return 1; }\n").unwrap();
    fs::write(root.join("src/view.jsx"), "export function View() { return null; }\n").unwrap();
    fs::write(root.join("src/cfg.cjs"), "module.exports = { ok: true };\n").unwrap();
    fs::write(root.join("src/mod.mts"), "export const mtsConst = 42;\n").unwrap();
    fs::write(root.join("src/mod.cts"), "export const ctsConst = 7;\n").unwrap();

    // Test files (should be flagged test = true)
    fs::write(
        root.join("src/app/order.service.spec.ts"),
        "export function specHelper() { return dispatchSync('test'); }\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/integration.test.ts"),
        "export function testIntegration() {}\n",
    )
    .unwrap();
}

#[tokio::test]
async fn ts_investigation_connect_shape_timeline_compare_and_walker_stats() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    create_ts_project_fixture(root);

    // 1. Verify FactIndex extraction details, walker exclusions, and test flagging
    let mut idx = FactIndex::new();
    let stats = idx.refresh(root);
    // Indexed TS/JS files: helpers.ts, order.service.ts, order-card.component.ts,
    // worker.mjs, widget.tsx, legacy.js, view.jsx, cfg.cjs, mod.mts, mod.cts,
    // order.service.spec.ts, integration.test.ts = 12
    assert_eq!(stats.ts_files, 12, "stats: {stats:?}");
    assert_eq!(stats.config_files, 1, "package.json");
    assert!(stats.skipped_by_language.is_empty());

    // Skipped directories & files must not be indexed
    for skipped_fn in [
        "ignoredNodeModules",
        "ignoredDist",
        "ignoredBuild",
        "ignoredOut",
        "ignoredAngular",
        "ignoredCoverage",
        "ignoredMinified",
        "ignoredDecl",
        "BIG",
    ] {
        assert!(
            idx.defs_by_name(skipped_fn).is_empty(),
            "{skipped_fn} must not be indexed"
        );
    }

    // Const value clipping (<= 60 chars) & SCREAMING_CASE const use
    let long_const = idx.defs_by_name("LONG_EXPORTED_LABEL");
    assert_eq!(long_const.len(), 1);
    assert!(
        long_const[0]
            .value
            .as_deref()
            .is_some_and(|v| v.chars().count() <= 60),
        "const value must be <= 60 chars: {:?}",
        long_const[0].value
    );
    let submit_def = idx.defs_by_name("OrderService::submitOrder")[0];
    assert!(
        idx.occurrences_in(submit_def.id)
            .iter()
            .any(|o| o.kind == OccKind::TypeUse && o.name == "DEFAULT_TIMEOUT_MS"),
        "SCREAMING_CASE identifier use must be indexed as TypeUse"
    );

    // Constructor call qualifier `this.orders.submitOrder(`
    let on_save_def = idx.defs_by_name("OrderCardComponent::onSave")[0];
    let on_save_occs = idx.occurrences_in(on_save_def.id);
    assert!(
        on_save_occs.iter().any(|o| {
            o.kind == OccKind::Call
                && o.name == "submitOrder"
                && o.qualifier.as_deref() == Some("this.orders")
                && o.is_method_call
        }),
        "this.orders.submitOrder must keep qualifier 'this.orders': {on_save_occs:?}"
    );
    let read_a_def = idx.defs_by_name("OrderCardComponent::readOptionA")[0];
    assert!(
        idx.occurrences_in(read_a_def.id)
            .iter()
            .any(|o| o.kind == OccKind::FieldRead && o.name == "mode" && o.qualifier.as_deref() == Some("params")),
        "params.mode must be indexed as FieldRead"
    );

    // Test flagging for *.spec.ts and tests/*.test.ts
    assert!(idx.defs_by_name("specHelper").iter().all(|d| d.test));
    assert!(idx.defs_by_name("testIntegration").iter().all(|d| d.test));
    let comp_defs = idx.defs_by_name("OrderCardComponent");
    assert_eq!(comp_defs.len(), 1);
    assert_eq!(comp_defs[0].attrs.len(), 1);
    assert!(comp_defs[0].attrs[0].starts_with("@Component("));
    let order_title_defs = idx.defs_by_name("OrderCardComponent::orderTitle");
    assert_eq!(order_title_defs.len(), 1);
    assert_eq!(order_title_defs[0].attrs, vec!["@Input()"]);
    assert!(idx
        .defs()
        .iter()
        .any(|d| d.kind == DefKind::Variant && d.name == "Running" && d.container.as_deref() == Some("SyncState")));

    // 2. Hub views: connect across two TS files with SYNTACTIC edges
    let hub = Hub::discover(Some(root), None).unwrap();

    let conn = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["OrderCardComponent::onSave", "normalizePayload"]
            }),
        )
        .await;
    assert!(!conn.is_error(), "{}", conn.summary);
    let conn_text = render_compact("read", &conn);
    assert!(
        conn_text.contains("OrderService::submitOrder")
            && conn_text.contains("dispatchSync")
            && conn_text.contains("normalizePayload")
            && conn_text.contains("SYNTACTIC")
            && conn_text.contains("index: 0 rust, 0 csharp, 12 ts/js, 1 config files;"),
        "unexpected TS connect output:\n{conn_text}"
    );

    // 3. shape of Angular-like component: fields + decorator attrs + reads/writes
    let shp = hub
        .dispatch(
            "read",
            json!({
                "view": "shape",
                "targets": ["OrderCardComponent"],
                "budget": 6000
            }),
        )
        .await;
    assert!(!shp.is_error(), "{}", shp.summary);
    let shp_text = render_compact("read", &shp);
    assert!(
        shp_text.contains("@Component(")
            && shp_text.contains("orderTitle: string  @Input()  c0 r1 w0 p0")
            && shp_text.contains("count: number  @Input({ required: true })  c0 r0 w1 p0")
            && shp_text.contains("status: string  c0 r0 w2 p0")
            && shp_text.contains("orders: OrderService  c0 r1 w0 p0")
            && shp_text.contains("methods (4): constructor, onSave, readOptionA, readOptionB"),
        "unexpected TS shape output:\n{shp_text}"
    );

    // 4. timeline of async .mjs function: await, throw, return, closure, trivial elision
    let tl = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "runBatch",
                "budget": 6000
            }),
        )
        .await;
    assert!(!tl.is_error(), "{}", tl.summary);
    let tl_text = render_compact("read", &tl);
    assert!(
        tl_text.contains("THROW")
            && tl_text.contains("AWAIT")
            && tl_text.contains("RETURN")
            && tl_text.contains("LOOP")
            && tl_text.contains("CLOSURE")
            && tl_text.contains("client.transform")
            && !tl_text.contains("console.log")
            && !tl_text.contains("JSON.stringify")
            && !tl_text.contains("String(x)"),
        "unexpected TS timeline output:\n{tl_text}"
    );

    // 5. compare of two TS functions reading keys via obj["k"] & .get("k") & params.k
    let cmp = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["readOptionA", "readOptionB"],
                "include": "all",
                "budget": 6000
            }),
        )
        .await;
    assert!(!cmp.is_error(), "{}", cmp.summary);
    let cmp_text = render_compact("read", &cmp);
    assert!(
        cmp_text.contains("startLine | top-level only | top-level only")
            && cmp_text.contains("arguments | top-level only | —")
            && cmp_text.contains("depth | arguments only | —")
            && cmp_text.contains("sharedKey | top-level only | top-level only")
            && cmp_text.contains("mode | read | —")
            && !cmp_text.contains("console.log"),
        "unexpected TS compare output:\n{cmp_text}"
    );

    hub.shutdown().await;
}

/// Read-only measurement against C:\Users\vmnas\source\repos\gmar-tikkun.
/// Run with:
/// `cargo test -p semantic --test investigation_ts_tests measure_gmar_tikkun_ts_investigation -- --ignored --nocapture`
#[tokio::test]
#[ignore]
async fn measure_gmar_tikkun_ts_investigation() {
    let repo_root = Path::new(r"C:\Users\vmnas\source\repos\gmar-tikkun");
    assert!(
        repo_root.is_dir(),
        "gmar-tikkun repo missing at {}",
        repo_root.display()
    );

    let mut idx = FactIndex::new();
    let t0 = Instant::now();
    let stats = idx.refresh(repo_root);
    let cold_ms = t0.elapsed().as_millis();
    println!(
        "GMAR_TIKKUN_COLD_INDEX total={} (rust={}, csharp={}, ts_js={}, config={}) defs={} occs={} cfg_toks={} parse_errs={} cold_ms={}",
        stats.total_files,
        stats.rust_files,
        stats.csharp_files,
        stats.ts_files,
        stats.config_files,
        stats.defs,
        stats.occs,
        stats.config_tokens,
        stats.parse_errors,
        cold_ms
    );

    let hub = Hub::discover(Some(repo_root), None).unwrap();
    let tl = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "synthesize",
                "budget": 8000
            }),
        )
        .await;
    assert!(!tl.is_error(), "{}", tl.summary);
    let rendered = tl.data.as_ref().unwrap()["content"].as_str().unwrap();
    println!("=== TIMELINE synthesize ===\n{rendered}\n=== END TIMELINE ===");
    hub.shutdown().await;
}

#[tokio::test]
async fn ts_body_summaries_when_sets_guarded_calls_and_bom_json() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("static/data")).unwrap();
    fs::write(root.join("package.json"), r#"{"name":"ts-v3-demo"}"#).unwrap();

    // DERIVATION src/player.ts:
    // L12 if (strict), L13 this.validateFrame(), L15 if (useExternal),
    // L16 this.retries = DEFAULT_SETTLE_MS, L18 this.applyOptions({ settleMs: DEFAULT_SETTLE_MS }),
    // L22 if (!useExternal), L23 this.legacyEmit(), L25 this.encrypted = true
    fs::write(
        root.join("src/player.ts"),
        r#"export const DEFAULT_SETTLE_MS = 250;

export class StreamPlayer {
  retries: number = 0;
  encrypted: boolean = false;

  validateFrame(): void {}
  legacyEmit(): void {}
  applyOptions(_opts: { settleMs: number }): void {}

  applyConfig(strict: boolean, useExternal: boolean): void {
    if (strict) {
      this.validateFrame();
    }
    if (useExternal) {
      this.retries = DEFAULT_SETTLE_MS;
    }
    this.applyOptions({ settleMs: DEFAULT_SETTLE_MS });
  }

  applyLegacy(useExternal: boolean): void {
    if (!useExternal) {
      this.legacyEmit();
    }
    this.encrypted = true;
  }
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("static/data/catalog.json"),
        "\u{feff}// catalog header\n{\n  \"applyConfig\": true,\n  \"profile\": \"strict_ts\",\n}\n",
    )
    .unwrap();

    let mut idx = FactIndex::new();
    let stats = idx.refresh(root);
    assert_eq!(stats.parse_errors, 0, "BOM + JSONC catalog.json must parse with 0 errors");
    assert_eq!(idx.config_tokens("apply_config").len(), 1);

    let hub = Hub::discover(Some(root), None).unwrap();

    let conn = hub
        .dispatch(
            "read",
            json!({
                "view": "connect",
                "targets": ["StreamPlayer::applyConfig", "validateFrame"],
                "budget": 4000
            }),
        )
        .await;
    assert!(!conn.is_error(), "{}", conn.summary);
    let conn_text = render_compact("read", &conn);
    assert!(
        conn_text.contains("this.validateFrame :13 (if strict)")
            && conn_text.contains("when: if strict :12 · if useExternal :15")
            && conn_text.contains("sets: this.retries = DEFAULT_SETTLE_MS :16 · settleMs: DEFAULT_SETTLE_MS :18")
            && conn_text.contains("static/data/catalog.json:3"),
        "expected TS connect V3 summary + BOM JSON hit:\n{conn_text}"
    );

    let tl = hub
        .dispatch(
            "read",
            json!({
                "view": "timeline",
                "target": "StreamPlayer::applyConfig",
                "include": "summary",
                "budget": 4000
            }),
        )
        .await;
    assert!(!tl.is_error(), "{}", tl.summary);
    let tl_text = render_compact("read", &tl);
    assert!(
        tl_text.contains("this.validateFrame :13 (if strict)")
            && tl_text.contains("when: if strict :12 · if useExternal :15")
            && tl_text.contains("sets: this.retries = DEFAULT_SETTLE_MS :16 · settleMs: DEFAULT_SETTLE_MS :18"),
        "expected TS timeline include='summary':\n{tl_text}"
    );

    let cmp = hub
        .dispatch(
            "read",
            json!({
                "view": "compare",
                "targets": ["StreamPlayer::applyConfig", "StreamPlayer::applyLegacy"],
                "include": "summary",
                "budget": 4000
            }),
        )
        .await;
    assert!(!cmp.is_error(), "{}", cmp.summary);
    let cmp_text = render_compact("read", &cmp);
    assert!(
        cmp_text.contains("this.validateFrame :13 (if strict)")
            && cmp_text.contains("when: if strict :12 · if useExternal :15")
            && cmp_text.contains("sets: this.retries = DEFAULT_SETTLE_MS :16 · settleMs: DEFAULT_SETTLE_MS :18")
            && cmp_text.contains("this.legacyEmit :23 (if !useExternal)")
            && cmp_text.contains("when: if !useExternal :22")
            && cmp_text.contains("sets: this.encrypted = true :25"),
        "expected TS compare include='summary':\n{cmp_text}"
    );

    hub.shutdown().await;
}
