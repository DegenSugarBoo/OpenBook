use super::*;

#[test]
fn default_tree_contains_all_panes() {
    let tree = build_default_tree();
    let ids = pane_tile_map(&tree);
    for pane in PaneKind::ALL {
        assert!(ids.contains_key(&pane), "missing pane: {:?}", pane);
    }
}

#[test]
fn migrate_from_legacy_layout_store_keeps_visibility() {
    let store = LegacyLayoutStore {
        schema_version: 1,
        active_profile: "Default".to_string(),
        profiles: vec![LegacyLayoutProfile {
            name: "Default".to_string(),
            prefs: LegacyLayoutPrefs {
                show_heatmap_window: false,
                show_order_book_window: true,
                show_impact_window: false,
                show_fill_kill_window: true,
                show_trades_tape_window: false,
            },
        }],
    };

    let migrated = migrate_v1_store(store);
    let mut tree = migrated.profiles[0].dock_tree.clone();
    let pane_ids = ensure_all_panes(&mut tree);
    assert!(!tree.tiles.is_visible(pane_ids[&PaneKind::Heatmap]));
    assert!(tree.tiles.is_visible(pane_ids[&PaneKind::OrderBook]));
    assert!(!tree.tiles.is_visible(pane_ids[&PaneKind::MarketImpact]));
    assert!(tree.tiles.is_visible(pane_ids[&PaneKind::FillKill]));
    assert!(!tree.tiles.is_visible(pane_ids[&PaneKind::TradesTape]));
}

#[test]
fn cannot_delete_last_profile() {
    let mut store = LayoutStoreV2::default();
    let result = store.delete_profile(0);
    assert!(result.is_err());
}

/// A layout store exactly as eframe 0.33 / egui_tiles 0.14 wrote it to `app.ron`.
const SAVED_LAYOUT_STORE_RON: &str = r#"(schema_version:2,active_profile:"Custom",profiles:[(name:"Default",dock_tree:(id:(18301399130266003730),root:Some((9)),tiles:(next_tile_id:10,tiles:{(4):Pane(FillKill),(5):Pane(TradesTape),(6):Container(Linear((children:[(5),(4)],dir:Horizontal,shares:(shares:{(5):0.6,(4):0.4})))),(3):Pane(MarketImpact),(1):Pane(Heatmap),(9):Container(Linear((children:[(7),(8)],dir:Horizontal,shares:(shares:{(8):0.26,(7):0.74})))),(2):Pane(OrderBook),(8):Container(Linear((children:[(2),(3)],dir:Vertical,shares:(shares:{(2):0.65,(3):0.35})))),(7):Container(Linear((children:[(1),(6)],dir:Vertical,shares:(shares:{(6):0.28,(1):0.72}))))},invisible:[]),height:None,width:None))])"#;

#[test]
fn layout_store_saved_by_previous_egui_tiles_still_loads() {
    let store: LayoutStoreV2 =
        ron::from_str(SAVED_LAYOUT_STORE_RON).expect("old layout store should deserialize");
    let store = sanitize_layout_store(store);
    assert_eq!(store.profiles.len(), 1);
    // Unknown active profile falls back to the first one.
    assert_eq!(store.active_profile, "Default");
    let mut tree = store.profiles[0].dock_tree.clone();
    let ids = ensure_all_panes(&mut tree);
    for pane in PaneKind::ALL {
        assert!(ids.contains_key(&pane), "missing pane: {:?}", pane);
    }
}

#[test]
fn layout_store_round_trips_through_ron() {
    let store = LayoutStoreV2::default();
    let text = ron::to_string(&store).expect("serialize");
    let back: LayoutStoreV2 = ron::from_str(&text).expect("deserialize");
    assert_eq!(back.profiles.len(), store.profiles.len());
    assert_eq!(back.active_profile, store.active_profile);
}

#[test]
fn incompatible_layout_store_fails_to_deserialize_so_default_is_used() {
    // `eframe::get_value` maps a deserialization error to `None`, after which
    // `OrderBookApp::new` falls through to `LayoutStoreV2::default()`.
    let garbage = "(schema_version:2,profiles:[(name:\"x\",dock_tree:(tiles:42))])";
    assert!(ron::from_str::<LayoutStoreV2>(garbage).is_err());
    let fallback = sanitize_layout_store(LayoutStoreV2::default());
    assert!(!fallback.profiles.is_empty());
}
