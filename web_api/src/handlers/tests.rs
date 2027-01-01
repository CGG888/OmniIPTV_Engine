#[cfg(test)]
mod admin_token_pair_tests {
    use super::super::resolve_admin_token;

    /// `off` is the default and needs no token; a blank mode normalises to it.
    #[test]
    fn off_needs_no_token() {
        let (mode, token) = resolve_admin_token("off", None, None).expect("off is always valid");
        assert_eq!(mode, "off");
        assert!(token.is_none());
        let (mode, _) = resolve_admin_token("", None, None).expect("blank means off");
        assert_eq!(mode, "off");
    }

    /// Switching the gate on with no token anywhere is exactly the state that
    /// makes the next boot fail, so it must be refused — but a token already in
    /// the file is enough for a mode-only change.
    #[test]
    fn switching_on_needs_a_token_from_somewhere() {
        assert!(resolve_admin_token("write", None, None).is_err());
        assert!(resolve_admin_token("all", Some("   "), None).is_err());
        let (mode, token) =
            resolve_admin_token("write", None, Some("s3cret-1")).expect("file token counts");
        assert_eq!(mode, "write");
        assert!(token.is_none(), "an unchanged token must not be rewritten");
        let (mode, token) =
            resolve_admin_token("all", Some("newtoken1"), None).expect("presented token counts");
        assert_eq!(mode, "all");
        assert_eq!(token.as_deref(), Some("newtoken1"));
    }

    /// The token is range-checked and trimmed, and must stay free of whitespace
    /// because the `OMNITOKEN/<token>` carrier ends at the first blank.
    #[test]
    fn presented_token_is_checked_and_trimmed() {
        assert!(resolve_admin_token("write", Some("short"), None).is_err());
        assert!(resolve_admin_token("write", Some("has space"), None).is_err());
        let long = "x".repeat(129);
        assert!(resolve_admin_token("write", Some(&long), None).is_err());
        let (_, token) = resolve_admin_token("write", Some("  padded-token  "), None)
            .expect("twelve characters after trimming is fine");
        assert_eq!(token.as_deref(), Some("padded-token"));
    }

    #[test]
    fn unknown_mode_is_rejected() {
        assert!(resolve_admin_token("sometimes", None, Some("s3cret-1")).is_err());
    }
}

#[cfg(test)]
mod unicast_source_match_tests {
    use super::super::*;
    use omni_core_logic::channel_manager::Channel;

    fn channel_with(url: &str) -> Channel {
        let mut c = Channel::new(1, "Test".into());
        c.add_source("src".into(), url.into(), 0);
        c
    }

    #[test]
    fn http_source_without_explicit_port_matches_normalized_authority() {
        let c = channel_with("http://Example.COM/live/stream.ts");
        // The proxy normalizes its authority to `host:80`; the matcher does the
        // same for the library URL, so the source is recognised at connect time.
        assert_eq!(
            match_unicast_source_in(std::slice::from_ref(&c), "example.com:80", "/live/stream.ts")
                .map(|(a, b, _)| (a, b)),
            Some((1, 0))
        );
        // An un-normalized request authority is accepted as well.
        assert_eq!(
            match_unicast_source_in(&[c], "EXAMPLE.com", "/live/stream.ts")
                .map(|(a, b, _)| (a, b)),
            Some((1, 0))
        );
    }

    #[test]
    fn userinfo_and_quality_suffix_do_not_break_source_matching() {
        let c = channel_with("http://user:pass@10.0.0.1:8080/a.ts$单播HD");
        assert_eq!(
            match_unicast_source_in(&[c], "10.0.0.1:8080", "/a.ts").map(|(a, b, _)| (a, b)),
            Some((1, 0))
        );
    }

    #[test]
    fn rtsp_source_matches_implicit_554_and_longest_path_wins() {
        let mut c = Channel::new(1, "Test".into());
        c.add_source("short".into(), "rtsp://10.0.0.2/ch".into(), 0);
        c.add_source("long".into(), "rtsp://10.0.0.2/ch/sub".into(), 1);
        assert_eq!(
            match_unicast_source_in(&[c], "10.0.0.2:554", "/ch/sub").map(|(a, b, _)| (a, b)),
            Some((1, 1))
        );
    }
}

#[cfg(test)]
mod upstream_query_token_tests {
    use super::super::*;

    fn cfg() -> seek::SeekConfig<'static> {
        seek::SeekConfig {
            enabled: false,
            name: None,
            end_name: None,
            offset: None,
            default_timezone: None,
        }
    }

    #[test]
    fn stripped_admin_token_keeps_the_question_mark() {
        let (q, _) = upstream_query(Some("foo=1&admin_token=s3cret"), &cfg(), &HeaderMap::new());
        assert_eq!(q, "?foo=1");
        let (q, _) = upstream_query(Some("admin_token=s3cret"), &cfg(), &HeaderMap::new());
        assert_eq!(q, "");
        let (q, _) = upstream_query(Some("foo=1"), &cfg(), &HeaderMap::new());
        assert_eq!(q, "?foo=1");
        let (q, _) = upstream_query(None, &cfg(), &HeaderMap::new());
        assert_eq!(q, "");
    }
}

#[cfg(test)]
mod upstream_forward_headers_tests {
    use super::super::*;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).expect("header name"),
                axum::http::HeaderValue::from_str(v).expect("header value"),
            );
        }
        h
    }

    fn get<'a>(hs: &'a [(String, String)], name: &str) -> Option<&'a str> {
        hs.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn count(hs: &[(String, String)], name: &str) -> usize {
        hs.iter().filter(|(k, _)| k == name).count()
    }

    #[test]
    fn session_credentials_are_not_forwarded() {
        let hs = upstream_forward_headers(
            &hm(&[
                ("referer", "http://portal/"),
                ("range", "npt=0-"),
                ("cookie", "token=abc"),
                ("authorization", "Basic c2VjcmV0"),
                ("proxy-authorization", "Basic cHJveHk="),
            ]),
            None,
            None,
        );
        assert_eq!(get(&hs, "referer"), Some("http://portal/"));
        assert_eq!(get(&hs, "range"), Some("npt=0-"));
        assert_eq!(get(&hs, "cookie"), None);
        assert_eq!(get(&hs, "authorization"), None);
        assert_eq!(get(&hs, "proxy-authorization"), None);
        // No UA from the player => engine default, plus a plain Accept.
        assert_eq!(get(&hs, "user-agent"), Some(upstream::DEFAULT_USER_AGENT));
        assert_eq!(get(&hs, "accept"), Some("*/*"));
    }

    #[test]
    fn player_ua_beats_engine_default() {
        let hs = upstream_forward_headers(&hm(&[("user-agent", "VLC/3.0")]), None, None);
        assert_eq!(get(&hs, "user-agent"), Some("VLC/3.0"));
        assert_eq!(count(&hs, "user-agent"), 1);
    }

    #[test]
    fn overrides_replace_instead_of_duplicating() {
        let hs = upstream_forward_headers(
            &hm(&[("user-agent", "VLC/3.0"), ("referer", "http://portal/")]),
            Some("Custom/9"),
            Some("http://forced/"),
        );
        assert_eq!(count(&hs, "user-agent"), 1);
        assert_eq!(get(&hs, "user-agent"), Some("Custom/9"));
        assert_eq!(count(&hs, "referer"), 1);
        assert_eq!(get(&hs, "referer"), Some("http://forced/"));
    }

    #[test]
    fn blank_overrides_count_as_unset() {
        let hs = upstream_forward_headers(&hm(&[("user-agent", "VLC/3.0")]), Some("   "), Some(""));
        assert_eq!(get(&hs, "user-agent"), Some("VLC/3.0"));
        assert!(get(&hs, "referer").is_none());
    }

    #[test]
    fn hop_by_hop_and_internal_headers_never_reach_upstream() {
        let hs = upstream_forward_headers(
            &hm(&[
                ("host", "origin.example.com"),
                ("connection", "keep-alive"),
                ("accept-encoding", "gzip, br"),
                ("content-length", "42"),
                ("x-omni-peer", "10.0.0.1"),
            ]),
            None,
            None,
        );
        for key in [
            "host",
            "connection",
            "accept-encoding",
            "content-length",
            "x-omni-peer",
        ] {
            assert!(get(&hs, key).is_none(), "{key} must not be forwarded");
        }
    }

    #[test]
    fn header_values_cannot_inject_a_new_line() {
        assert_eq!(sanitize_header_value("a\r\nX-Evil: 1"), "a  X-Evil: 1");
        assert_eq!(sanitize_header_value("  v  "), "v");
    }

    #[test]
    fn upstream_redirects_come_back_through_the_proxy() {
        // Absolute operator URL → engine path (the player cannot reach the
        // operator's network, so handing this out verbatim breaks the channel).
        assert_eq!(
            rewrite_redirect_location(
                "http://124.232.231.172:8089/000000002000/index.m3u8?x=1",
                "124.232.231.172:8089"
            ),
            "/http/124.232.231.172:8089/000000002000/index.m3u8?x=1"
        );
        // Root-relative Location keeps the upstream authority.
        assert_eq!(
            rewrite_redirect_location("/other/index.m3u8", "10.0.0.5:8080"),
            "/http/10.0.0.5:8080/other/index.m3u8"
        );
        // https:// and odd shapes are handed through (no TLS proxy exists).
        assert_eq!(
            rewrite_redirect_location("https://cdn.example/x.ts", "10.0.0.5:8080"),
            "https://cdn.example/x.ts"
        );
        assert_eq!(
            rewrite_redirect_location("segment1.ts", "10.0.0.5:8080"),
            "segment1.ts"
        );
    }
}

#[cfg(test)]
#[cfg(test)]
mod seek_profile_tests {
    use super::super::interface_id_from_owner;

    /// P1-2: only `interface:<id>` owners map to an interface profile; manual
    /// and malformed owner labels fall back to the global settings.
    #[test]
    fn interface_owner_maps_to_interface_id() {
        assert_eq!(interface_id_from_owner("interface:3"), Some(3));
        assert_eq!(interface_id_from_owner(" Interface:12 "), Some(12));
        assert_eq!(interface_id_from_owner("interface:0"), None);
        assert_eq!(interface_id_from_owner("interface:abc"), None);
        assert_eq!(interface_id_from_owner("manual:abc"), None);
        assert_eq!(interface_id_from_owner(""), None);
    }
}

mod import_scope_tests {
    use super::super::*;

    #[test]
    fn supplement_aliases_are_conservative_and_never_guess_similar_names() {
        let canonical = |raw: &str| supplement_name_aliases(raw).into_iter().next().unwrap();
        for raw in [
            "惠州综合",
            "惠州综合高清",
            "惠州电视台综合频道",
            "惠州广播电视台综合频道高清",
        ] {
            assert_eq!(canonical(raw), "惠州综合", "{raw}");
        }
        assert_eq!(canonical("惠州公共频道"), "惠州公共");
        assert_eq!(canonical("惠州新闻综合频道"), "惠州新闻综合");
        // Spelling noise already understood by the engine does not merge a
        // different city or a different station.
        assert_eq!(canonical("惠州市综合"), "惠州市综合");
        assert_eq!(canonical("深圳公共频道"), "深圳公共");
        // CCTV keys retain their established family/episode identity.
        assert_eq!(
            supplement_name_aliases("CCTV-1综合高清"),
            vec!["CCTV1".to_string()]
        );
        assert_eq!(
            supplement_name_aliases("CCTV-5高清"),
            vec!["CCTV5".to_string()]
        );
        assert_eq!(
            supplement_name_aliases("CCTV-5+高清"),
            vec!["CCTV5+".to_string()]
        );
        assert!(!supplement_name_aliases("CCTV-5+高清").contains(&"CCTV5".to_string()));
        assert_eq!(canonical("CCTV-16 4K"), "CCTV164K");

        // Display-only differences are folded for comparison with the official
        // list, without removing meaningful variant qualifiers.
        assert_eq!(canonical("深圳卫视 4K"), "深圳卫视4k");
        assert_eq!(canonical("深圳卫视4k超高清"), "深圳卫视4k");
        assert_eq!(canonical("北京卫视 4K"), "北京卫视4k");
        for raw in [
            "广东卫视时移专用(广东卫视)",
            "IPTV魅力时尚",
            "CETV-4高清",
            "山东教育卫视",
            "金鹰纪实超清测试",
        ] {
            assert!(supplement_name_aliases(raw).len() > 1, "{raw}");
        }
        assert!(!supplement_name_aliases("IPTV1高清").contains(&"1".to_string()));
        // 4K descriptor variants fold to one 4K family, while 广东4K and
        // 广东卫视4K stay separate channels.
        assert_eq!(canonical("广东4K 宽色域AVS2(4k)"), "广东4k");
        assert_eq!(canonical("广东4K超高清 窄色域 30"), "广东4k");
        assert_eq!(canonical("广东卫视 25p 4K"), "广东卫视4k");
        assert_eq!(canonical("广东卫视4k超高清25p"), "广东卫视4k");
        assert_ne!(canonical("广东4K"), canonical("广东卫视4K"));
        // Non-4K quality variants share the base station alias.
        assert_eq!(canonical("湖南卫视超清"), "湖南卫视");
        assert_eq!(canonical("广东体育超清"), "广东体育");
        assert!(
            supplement_name_aliases("广东体育（深圳）").contains(&"广东体育（深圳）".to_string())
        );
        assert!(!supplement_name_aliases("广东体育（深圳）").contains(&"广东体育".to_string()));
    }

    #[test]
    fn supplement_clustering_merges_alias_variants_and_keeps_4k_stations_apart() {
        let text = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-name=\"IPTV魅力时尚\",魅力时尚\nhttp://a\n",
            "#EXTINF:-1 tvg-name=\"IPTV魅力时尚\",IPTV魅力时尚\nhttp://b\n",
            "#EXTINF:-1 tvg-name=\"CETV-4\",CETV-4高清\nhttp://c\n",
            "#EXTINF:-1 tvg-name=\"CETV4\",CETV4\nhttp://d\n",
            "#EXTINF:-1 tvg-name=\"山东教育\",山东教育\nhttp://e\n",
            "#EXTINF:-1 tvg-name=\"山东教育\",山东教育卫视\nhttp://f\n",
            "#EXTINF:-1,广东4K\nhttp://g\n",
            "#EXTINF:-1,广东4K超高清 窄色域 30\nhttp://h\n",
            "#EXTINF:-1,广东卫视 25p 4K\nhttp://i\n",
            "#EXTINF:-1,广东卫视4k超高清25p\nhttp://j\n",
            "#EXTINF:-1,湖南卫视超清\nhttp://k\n",
            "#EXTINF:-1,湖南卫视\nhttp://l\n",
            "#EXTINF:-1 tvg-name=\"睛彩\",睛彩篮球高清\nhttp://m\n",
            "#EXTINF:-1 tvg-name=\"睛彩\",睛彩竞技高清\nhttp://n\n",
            "#EXTINF:-1 tvg-name=\"CCTV-16\",CCTV-16 4K\nhttp://o\n",
            "#EXTINF:-1 tvg-name=\"CCTV-16\",CCTV-16高清\nhttp://p\n",
            "#EXTINF:-1,广东体育\nhttp://q\n",
            "#EXTINF:-1,广东体育超清\nhttp://r\n",
            "#EXTINF:-1 tvg-name=\"CCTV-5\",CCTV-5体育\nhttp://s\n",
            "#EXTINF:-1 tvg-name=\"CCTV-5\",CCTV-5+高清\nhttp://t\n",
            "#EXTINF:-1,CCTV-14少儿\nhttp://u\n",
            "#EXTINF:-1,CCTV-14高清\nhttp://v\n",
            "#EXTINF:-1,CCTV-14少儿频道\nhttp://w\n",
            "#EXTINF:-1 tvg-name=\"CCTV-5\",CCTV-5＋体育高清-测试\nhttp://x\n"
        );
        let entries = crate::m3u_exporter::parse_m3u(text).unwrap();
        let keys = super::super::supplement_cluster_keys(&entries);
        assert_eq!(keys[0], keys[1], "IPTV prefix alias");
        assert_eq!(keys[2], keys[3], "CETV punctuation/quality variant");
        assert_eq!(keys[4], keys[5], "山东教育卫视 alias");
        assert_eq!(keys[6], keys[7], "广东4K descriptor variants");
        assert_eq!(keys[8], keys[9], "广东卫视4K descriptor variants");
        assert_eq!(keys[10], keys[11], "超清 merges into base channel");
        assert_ne!(keys[6], keys[8], "广东4K != 广东卫视4K");
        // Deterministic shortest alias keys match existing import_key values.
        assert_eq!(keys[0].as_deref(), Some("魅力时尚"));
        assert_eq!(keys[2].as_deref(), Some("cetv4"));
        assert_eq!(keys[6].as_deref(), Some("广东4k"));
        assert_eq!(keys[8].as_deref(), Some("广东卫视4k"));
        // A generic `tvg-name` (睛彩 / CCTV-16) must not fold distinct channels.
        assert_ne!(keys[12], keys[13], "睛彩篮球 != 睛彩竞技");
        assert_ne!(keys[14], keys[15], "CCTV-16 4K != CCTV-16");
        // 广东体育 quality variants fold into one channel.
        assert_eq!(keys[16], keys[17], "广东体育超清 merges into 广东体育");
        assert_eq!(keys[16].as_deref(), Some("广东体育"));
        // CCTV-5 and CCTV-5+ never merge, even when the playlist gives both a
        // generic `tvg-name="CCTV-5"`; the plus sign stays part of the key.
        assert_ne!(keys[18], keys[19], "CCTV-5 != CCTV-5+");
        assert_eq!(keys[18].as_deref(), Some("CCTV5"));
        assert_eq!(keys[19].as_deref(), Some("CCTV5+"));
        // All CCTV-14 spellings reduce to one identity.
        assert_eq!(keys[20], keys[21]);
        assert_eq!(keys[20], keys[22]);
        assert_eq!(keys[20].as_deref(), Some("CCTV14"));
        // The operator portal's full-width plus must stay on the 5+ identity.
        assert_eq!(keys[23], keys[19]);
        assert_eq!(keys[23].as_deref(), Some("CCTV5+"));
        assert_ne!(keys[23], keys[18]);
    }

    #[test]
    fn canonical_channel_key_handles_fetch_variants() {
        assert_eq!(canonical_channel_key("广东体育"), "广东体育");
        assert_eq!(canonical_channel_key("广东体育超清"), "广东体育");
        assert_ne!(canonical_channel_key("广东体育（深圳）"), "广东体育");
        assert_eq!(canonical_channel_key("广东4K"), "广东4k");
        assert_eq!(canonical_channel_key("广东4K超高清 窄色域 30"), "广东4k");
        assert_eq!(canonical_channel_key("广东卫视4k"), "广东卫视4k");
        assert_eq!(canonical_channel_key("广东卫视4k超高清25p"), "广东卫视4k");
        assert_ne!(
            canonical_channel_key("广东4K"),
            canonical_channel_key("广东卫视4k")
        );
        assert_eq!(canonical_channel_key("CCTV-5体育"), "CCTV5");
        assert_eq!(canonical_channel_key("CCTV-5高清"), "CCTV5");
        assert_eq!(canonical_channel_key("CCTV-5+高清"), "CCTV5+");
        assert_eq!(canonical_channel_key("CCTV-5+体育高清-测试"), "CCTV5+");
        assert_eq!(canonical_channel_key("CCTV-5＋体育高清-测试"), "CCTV5+");
        assert_ne!(
            canonical_channel_key("CCTV-5体育"),
            canonical_channel_key("CCTV-5+体育")
        );
        assert_eq!(canonical_channel_key("CCTV-14少儿"), "CCTV14");
        assert_eq!(canonical_channel_key("CCTV-14高清"), "CCTV14");
        assert_eq!(canonical_channel_key("CCTV-14少儿频道"), "CCTV14");
    }

    #[tokio::test]
    async fn official_refresh_normalizes_variants_and_collapses_old_duplicate_rows() {
        use omni_core_logic::settings::Settings;
        use std::sync::Arc;

        let path = std::env::temp_dir().join(format!(
            "omni-import-norm-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"广东体育\" group-title=\"体育频道\",广东体育\n",
                "rtp://239.8.0.1:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV-14少儿\" group-title=\"少儿频道\",CCTV-14少儿\n",
                "rtp://239.8.0.2:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        // Reproduce the duplicate rows a pre-fix official capture left behind:
        // same station under a variant spelling, with only official sources.
        for (channel_id, name, number, tvg) in [
            ("ch_100", "广东体育超清", 100, "广东体育超清"),
            ("ch_101", "CCTV-14高清", 101, "CCTV-14高清"),
        ] {
            let source: String =
                sqlx::query_scalar("SELECT sources FROM logical_channels WHERE name = ?")
                    .bind(if name.starts_with("广东") {
                        "广东体育"
                    } else {
                        "CCTV-14少儿"
                    })
                    .fetch_one(&state.db)
                    .await
                    .unwrap();
            sqlx::query(
                "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id, sources, active_source, group_name, import_key)
                 VALUES (?, ?, ?, ?, ?, 0, '旧分组', ?)",
            )
            .bind(channel_id)
            .bind(name)
            .bind(number)
            .bind(tvg)
            .bind(&source)
            .bind(tvg)
            .execute(&state.db)
            .await
            .unwrap();
        }

        // Next official capture: canonical tvg-id for each alias family.
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"广东体育\" tvg-name=\"广东体育\" group-title=\"体育频道\",广东体育\n",
                "rtp://239.8.0.3:5140\n",
                "#EXTINF:-1 tvg-id=\"广东体育\" tvg-name=\"广东体育超清\" group-title=\"体育频道\",广东体育超清\n",
                "rtp://239.8.0.4:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV14\" tvg-name=\"CCTV-14少儿\" group-title=\"央视\",CCTV-14少儿\n",
                "rtp://239.8.0.5:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV14\" tvg-name=\"CCTV-14高清\" group-title=\"央视\",CCTV-14高清\n",
                "rtp://239.8.0.6:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();

        let rows: Vec<(String, String, Option<String>, String, i64)> = sqlx::query_as(
            "SELECT name, COALESCE(group_name,''), epg_channel_id, sources, active_source
             FROM logical_channels ORDER BY number",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(
            rows.len(),
            2,
            "old variant rows collapse into their base channel"
        );
        let gd = rows.iter().find(|r| r.0 == "广东体育").unwrap();
        let gd_sources: Vec<Value> = serde_json::from_str(&gd.3).unwrap();
        assert_eq!(gd_sources.len(), 2, "both variant sources stay on 广东体育");
        assert_eq!(gd.1, "体育频道");
        assert!(!rows.iter().any(|r| r.0 == "广东体育超清"));
        let cctv = rows.iter().find(|r| r.0 == "CCTV-14少儿").unwrap();
        let cctv_sources: Vec<Value> = serde_json::from_str(&cctv.3).unwrap();
        assert_eq!(cctv_sources.len(), 2);
        assert_eq!(
            cctv.1, "央视",
            "CCTV-14 belongs to 央视 after the official refresh"
        );
        assert!(!rows.iter().any(|r| r.0 == "CCTV-14高清"));

        // Portal spellings: the clean descriptive name wins over bare
        // abbreviations (`CCTV-1综合` not `CCTV-1`, `CCTV-5+体育` not
        // `CCTV-5+`), and supplement display labels are normalized too.
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"CCTV1\" group-title=\"央视\",CCTV-1\n",
                "rtp://239.8.0.7:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV1\" group-title=\"央视\",CCTV-1综合\n",
                "rtp://239.8.0.8:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV1\" group-title=\"央视\",CCTV-1高清4M\n",
                "rtp://239.8.0.9:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV5+\" group-title=\"央视\",CCTV-5+高清\n",
                "rtp://239.8.0.10:5140\n",
                "#EXTINF:-1 tvg-id=\"CCTV5+\" group-title=\"央视\",CCTV-5＋体育高清-测试\n",
                "rtp://239.8.0.11:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let names: Vec<String> = sqlx::query_scalar("SELECT name FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert!(names.iter().any(|n| n == "CCTV-1综合"), "{names:?}");
        assert!(names.iter().any(|n| n == "CCTV-5+体育"), "{names:?}");
        assert!(!names.iter().any(|n| n == "CCTV-1" || n == "CCTV-5+"));
        assert!(!names
            .iter()
            .any(|n| n.contains("高清") || n.contains("测试")));

        let supp_sz = manual_import_scope(Some("supplement"), Some("sz-list"), Some("sz"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 group-title=\"4K频道\",深圳卫视4k超高清\n",
                "rtp://239.8.0.12:5140\n",
                "#EXTINF:-1 group-title=\"4K频道\",深圳卫视 25p 4K\n",
                "http://cdn.example/live/sz4k\n",
                "#EXTINF:-1 group-title=\"4K频道\",深圳卫视 4K\n",
                "rtsp://cdn.example/live/sz4k-rtsp\n"
            ))
            .unwrap(),
            Some("sz-list"),
            true,
            true,
            Some(&supp_sz),
        )
        .await
        .unwrap();
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, COALESCE(sources,'[]') FROM logical_channels WHERE name LIKE '深圳卫视%'",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "all three 4K spellings converge: {rows:?}");
        assert_eq!(rows[0].0, "深圳卫视4K");
        let sz_sources: Vec<Value> = serde_json::from_str(&rows[0].1).unwrap();
        assert_eq!(sz_sources.len(), 3);
        assert!(sz_sources
            .iter()
            .any(|s| s["url"] == "http://cdn.example/live/sz4k"));
        assert!(sz_sources
            .iter()
            .any(|s| s["url"] == "rtsp://cdn.example/live/sz4k-rtsp"));

        // Paid CCTV-network channels are 付费频道 after a normalize pass.
        for (name, group) in [
            ("快乐垂钓", "付费频道"),
            ("求索纪录", "付费频道"),
            ("天元围棋", "付费频道"),
            ("国学", "付费频道"),
        ] {
            assert_eq!(crate::iptv_interface::auto_group(name), group);
        }

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn supplement_row_matching_checks_name_epg_and_import_key() {
        assert!(supplement_row_matches(
            "惠州综合",
            Some("hzzh"),
            Some("hzzh"),
            "惠州电视台综合频道"
        ));
        assert!(supplement_row_matches(
            "广电地方台",
            Some("惠州综合高清"),
            None,
            "惠州电视台综合频道"
        ));
        assert!(supplement_row_matches(
            "广电地方台",
            None,
            Some("惠州公共频道"),
            "惠州公共"
        ));
        assert!(!supplement_row_matches(
            "深圳综合",
            Some("szzh"),
            Some("szzh"),
            "惠州综合"
        ));
        assert!(!supplement_row_matches("惠州教育", None, None, "惠州综合"));

        // Official rows with concise names match the community list's display
        // variants, while plus-numbered CCTV channels always stay separate.
        assert!(supplement_row_matches(
            "北京卫视4K",
            None,
            Some("北京卫视4k"),
            "北京卫视 4k"
        ));
        assert!(supplement_row_matches(
            "广东卫视时移专用",
            None,
            Some("广东卫视时移专用"),
            "广东卫视时移专用(广东卫视)"
        ));
        assert!(supplement_row_matches(
            "魅力时尚",
            None,
            Some("魅力时尚"),
            "iptv魅力时尚"
        ));
        assert!(supplement_row_matches(
            "CETV4",
            None,
            Some("cetv4"),
            "cetv-4"
        ));
        assert!(supplement_row_matches(
            "山东教育",
            None,
            Some("山东教育"),
            "山东教育卫视"
        ));
        assert!(supplement_row_matches(
            "金鹰纪实",
            None,
            Some("金鹰纪实"),
            "金鹰纪实超清测试"
        ));
        assert!(!supplement_row_matches(
            "CCTV-5体育",
            Some("CCTV5"),
            Some("CCTV5"),
            "CCTV5+"
        ));
        assert!(!supplement_row_matches(
            "CCTV-5+",
            Some("CCTV5+"),
            Some("CCTV5+"),
            "CCTV5"
        ));
        assert!(!supplement_row_matches(
            "广东体育",
            None,
            Some("广东体育"),
            "广东体育（深圳）"
        ));
        assert!(supplement_row_matches(
            "广东4K",
            None,
            Some("广东4k"),
            "广东4K 宽色域AVS2(4k)"
        ));
        assert!(!supplement_row_matches(
            "广东4K",
            None,
            Some("广东4k"),
            "广东卫视4K"
        ));
        assert!(supplement_row_matches(
            "湖南卫视",
            None,
            Some("湖南卫视"),
            "湖南卫视超清"
        ));
    }

    #[test]
    fn supplement_region_gate_excludes_another_regions_exclusive_source() {
        let json = |items: Vec<Value>| serde_json::to_string(&items).unwrap();
        assert!(supplement_row_region_compatible(
            &json(vec![json!({})]),
            "HZ"
        ));
        assert!(supplement_row_region_compatible(
            &json(vec![json!({"region": "global"}), json!({"region": "hz"})]),
            "HZ"
        ));
        assert!(!supplement_row_region_compatible(
            &json(vec![json!({"region": "FS"}), json!({"region": "GZ"})]),
            "HZ"
        ));
        assert!(!supplement_row_region_compatible("not-json", "HZ"));
    }

    #[test]
    fn supplement_scope_gate_requires_same_operator_and_line() {
        let json = |items: Vec<Value>| serde_json::to_string(&items).unwrap();
        let scope = ImportScope {
            role: "supplement".into(),
            owner: "interface:9".into(),
            region: "DG".into(),
            service_region: "DG".into(),
            operator: "telecom".into(),
            line_id: 11,
            line_key: "GD-441900-telecom-city".into(),
            ..Default::default()
        };
        assert!(supplement_row_scope_compatible(
            &json(vec![json!({"operator":"telecom","line_id":11,"line_key":"GD-441900-telecom-city"})]),
            &scope
        ));
        // Legacy untagged sources stay eligible for compatibility.
        assert!(supplement_row_scope_compatible(&json(vec![json!({})]), &scope));
        assert!(!supplement_row_scope_compatible(
            &json(vec![json!({"operator":"mobile","line_id":11})]),
            &scope
        ));
        assert!(!supplement_row_scope_compatible(
            &json(vec![json!({"operator":"telecom","line_id":12})]),
            &scope
        ));
        assert!(!supplement_row_scope_compatible("not-json", &scope));
    }

    #[test]
    fn only_the_owning_snapshot_may_refresh_a_source() {
        let official = ImportScope::normalized("Official", "Interface:One", "sz");
        let source = |domain: &str, role: &str, owner: &str| json!({"id": 1, "url": "rtp://239.253.43.71:5146", "domain": domain, "role": role, "owner": owner});
        let owned = source("iptv-one", "official", "interface:one");
        assert!(owned_by_scope(&owned, &official, "iptv-one"));
        // Same owner survives a domain rename: ownership is the stable
        // interface snapshot, not the mutable display label.
        assert!(owned_by_scope(&owned, &official, "iptv-two"));
        assert!(!owned_by_scope(
            &source("iptv-one", "supplement", "region-sz"),
            &official,
            "iptv-one"
        ));
        assert!(!owned_by_scope(
            &source("iptv-one", "official", "interface:two"),
            &official,
            "iptv-one"
        ));
        // Untagged captures from older releases are adopted only by the
        // official importer on the very same non-empty domain.
        assert!(owned_by_scope(
            &json!({"domain": "iptv-one"}),
            &official,
            "iptv-one"
        ));
        assert!(!owned_by_scope(
            &json!({"domain": "iptv-two"}),
            &official,
            "iptv-one"
        ));
        assert!(!owned_by_scope(&json!({}), &official, ""));
    }

    #[test]
    fn durable_interface_owner_survives_label_changes_and_adopts_legacy_domain_owner() {
        let official = interface_import_scope(7, "hz");
        assert_eq!(official.owner, "interface:7");
        let canonical = json!({
            "domain": "old-label", "role": "official", "owner": "interface:7"
        });
        assert!(owned_by_scope(&canonical, &official, "renamed-label"));

        // Rows written before owners became stable used the mutable domain.
        let legacy = json!({
            "domain": "renamed-label", "role": "official", "owner": "interface:renamed-label"
        });
        assert!(owned_by_scope(&legacy, &official, "renamed-label"));
        assert!(!owned_by_scope(
            &legacy,
            &interface_import_scope(8, "hz"),
            "other-label"
        ));
        assert!(!owned_by_scope(
            &json!({"domain": "renamed-label", "role": "official", "owner": "interface:other"}),
            &official,
            "renamed-label"
        ));
        assert!(!owned_by_scope(
            &legacy,
            &ImportScope::normalized("supplement", "manual:legacy", "HZ"),
            "renamed-label"
        ));
    }

    #[tokio::test]
    async fn releasing_an_interface_prunes_only_its_sources_and_migrants_health() {
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-interface-release-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope_for_service(7, "official", "DG", "DG");
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\n",
            "rtp://239.1.1.1:5140\n",
            "#EXTINF:-1 tvg-id=\"gdtv\" tvg-name=\"广东卫视\",广东卫视\n",
            "rtp://239.1.1.2:5140\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("dg-list"), Some("dg"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\n",
                "rtp://239.9.9.9:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        // The same interface id in the supplement role owns a separate source
        // on the same channel. It must survive an official release, and its own
        // release must leave the foreign manual source untouched.
        let own_supplement = interface_import_scope_for_service(7, "supplement", "GZ", "DG");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"cctv1\" tvg-name=\"CCTV1\",CCTV1\n",
                "rtp://239.9.9.8:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&own_supplement),
        )
        .await
        .unwrap();
        let rows: Vec<(i64, String)> =
            sqlx::query_as("SELECT number, sources FROM logical_channels ORDER BY number")
                .fetch_all(&state.db)
                .await
                .unwrap();
        assert_eq!(rows.len(), 2);
        let shared: Vec<Value> = serde_json::from_str(&rows[0].1).unwrap();
        assert_eq!(shared.len(), 3);
        assert_eq!(shared[0]["owner"], "interface:7");
        assert_eq!(shared[0]["region"], "DG");
        assert_eq!(shared[0]["service_region"], "DG");
        assert_eq!(shared[1]["region"], "DG");
        assert_eq!(shared[1]["service_region"], "DG");
        let own_supplement_id = shared[2]["id"].as_u64().unwrap() as i64;
        let supplement_id = shared[1]["id"].as_u64().unwrap() as i64;
        assert_eq!(shared[2]["role"], "supplement");
        assert_eq!(shared[2]["owner"], "interface:7");
        assert_eq!(shared[2]["region"], "GZ");
        assert_eq!(
            shared[2]["service_region"], "DG",
            "a regional supplement records its origin separately from the account's service region"
        );
        sqlx::query(
            "INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms) VALUES (?, 0, 0, 'old failure', 10, 'healthy', 20)",
        )
        .bind(rows[0].0)
        .execute(&state.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms) VALUES (?, 1, 1, NULL, 30, 'stale', 40)",
        )
        .bind(rows[0].0)
        .execute(&state.db)
        .await
        .unwrap();

        release_interface_sources(&state, 7, "iptv-7")
            .await
            .unwrap();
        let remaining: Vec<(i64, String, i64)> =
            sqlx::query_as("SELECT number, sources, active_source FROM logical_channels")
                .fetch_all(&state.db)
                .await
                .unwrap();
        assert_eq!(remaining.len(), 1, "the interface-only channel is removed");
        let kept: Vec<Value> = serde_json::from_str(&remaining[0].1).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0]["url"], "rtp://239.9.9.9:5140");
        assert_eq!(kept[0]["role"], "supplement");
        assert_eq!(kept[0]["id"].as_i64().unwrap(), supplement_id);
        assert_eq!(kept[1]["url"], "rtp://239.9.9.8:5140");
        assert_eq!(kept[1]["role"], "supplement");
        assert_eq!(kept[1]["owner"], "interface:7");
        assert_eq!(kept[1]["id"].as_i64().unwrap(), own_supplement_id);
        assert_eq!(remaining[0].2, 0, "the surviving supplement becomes active");
        let health: Vec<(i64, i64, i64, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT channel_id, source_index, ok, err, data_state FROM channel_source_status",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(health.len(), 1);
        assert_eq!(health[0].0, rows[0].0);
        assert_eq!(health[0].1, 0, "health follows the surviving source id");
        assert_eq!(
            health[0].2, 1,
            "the removed interface failure is not inherited"
        );
        assert!(health[0].3.is_none());
        assert_eq!(health[0].4.as_deref(), Some("stale"));

        // Repeating release is harmless; re-enabling can never revive old rows.
        release_interface_sources(&state, 7, "iptv-7")
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logical_channels")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(count, 1);
        release_interface_sources_for_role(&state, 7, "supplement", "iptv-7")
            .await
            .unwrap();
        let remaining: Vec<(String,)> = sqlx::query_as("SELECT sources FROM logical_channels")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1);
        let kept: Vec<Value> = serde_json::from_str(&remaining[0].0).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["id"].as_i64().unwrap(), supplement_id);
        assert_eq!(kept[0]["url"], "rtp://239.9.9.9:5140");
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn supplement_matching_folds_aliases_but_respects_sources_regions_and_ambiguity() {
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-supplement-match-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official_hz = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"hzzh\" tvg-name=\"惠州综合\",惠州综合\n",
                "rtp://239.1.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"gdtv\" tvg-name=\"广东卫视\",广东卫视\n",
                "rtp://239.1.1.2:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official_hz),
        )
        .await
        .unwrap();
        let official_fs = interface_import_scope(8, "FS");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"fs-public\",公共频道\n",
                "rtp://239.1.1.3:5140\n"
            ))
            .unwrap(),
            Some("iptv-8"),
            true,
            true,
            Some(&official_fs),
        )
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("hz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"1001\" tvg-name=\"惠州综合高清\",惠州综合高清\n",
                "rtp://239.2.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"1002\" tvg-name=\"惠州电视台综合频道\",惠州电视台综合频道\n",
                "rtp://239.2.1.2:5140\n",
                "#EXTINF:-1 tvg-id=\"1003\",惠州公共频道\n",
                "rtp://239.2.1.3:5140\n"
            ))
            .unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let rows: Vec<(String, Option<String>, Option<String>, String, i64)> = sqlx::query_as(
            "SELECT name, import_key, epg_channel_id, sources, active_source FROM logical_channels ORDER BY number",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        // Two HZ official channels, one FS-only generic name, and one new HZ
        // supplement. The FS channel must not absorb the HZ supplement.
        assert_eq!(rows.len(), 4);
        let (_, _, _, mixed_json, active) = rows.iter().find(|row| row.0 == "惠州综合").unwrap();
        let mixed: Vec<Value> = serde_json::from_str(mixed_json).unwrap();
        assert_eq!(
            mixed.len(),
            3,
            "two supplement variants merge into one official channel"
        );
        assert_eq!(mixed[0]["role"], "official");
        assert_eq!(mixed[0]["url"], "rtp://239.1.1.1:5140");
        assert!(mixed[1..]
            .iter()
            .all(|source| source["role"] == "supplement"
                && source["region"] == "HZ"
                && source["owner"] == "manual:hz-list"));
        assert_eq!(
            *active, 0,
            "a supplement never displaces the official source"
        );
        let (_, import_key, epg, _, _) = rows.iter().find(|row| row.0 == "惠州公共频道").unwrap();
        assert_eq!(import_key.as_deref(), Some("惠州公共"));
        assert_eq!(
            epg.as_deref(),
            Some("惠州公共"),
            "new supplements use the canonical identity, not tvg-id 1003"
        );
        let (_, _, _, fs_json, _) = rows.iter().find(|row| row.0 == "公共频道").unwrap();
        let fs: Vec<Value> = serde_json::from_str(fs_json).unwrap();
        assert_eq!(fs.len(), 1);
        assert_eq!(fs[0]["region"], "FS");

        // Ordinary unscoped imports still group by tvg-id/name exactly as
        // before. Two deliberately different spellings remain two rows.
        let plain = ImportScope::normalized("manual", "manual:ambiguous", "");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"1101\",惠州教育综合频道\n",
                "rtp://239.3.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"1102\",惠州教育综合\n",
                "rtp://239.3.1.2:5140\n"
            ))
            .unwrap(),
            Some("plain-list"),
            true,
            true,
            Some(&plain),
        )
        .await
        .unwrap();
        let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logical_channels")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(before, 6);
        let ambiguous = manual_import_scope(Some("supplement"), Some("hz-ambiguous"), Some("hz"))
            .unwrap()
            .unwrap();
        let error = run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-id=\"1201\",惠州少儿高清\n",
                "rtp://239.4.1.1:5140\n",
                "#EXTINF:-1 tvg-id=\"1202\",惠州教育综合高清\n",
                "rtp://239.4.1.2:5140\n"
            ))
            .unwrap(),
            Some("hz-ambiguous"),
            true,
            true,
            Some(&ambiguous),
        )
        .await
        .unwrap_err();
        assert!(
            error.contains("Ambiguous supplement channel '惠州教育综合'"),
            "{error}"
        );
        assert!(error.contains("resolve the ambiguity"), "{error}");
        let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logical_channels")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(
            after, before,
            "ambiguity rejects the whole import before writing any channel"
        );
        let leaked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logical_channels WHERE sources LIKE '%239.4.%'",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(leaked, 0);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn provenance_is_emitted_and_official_precedes_supplement_and_manual() {
        let scope = ImportScope::normalized("official", "interface:one", "sz");
        let value = source_json(
            1,
            "source".into(),
            "rtp://239.1.1.1:5140",
            1,
            "IPTV-One",
            None,
            Some(&scope),
        );
        assert_eq!(value["domain"], "iptv-one");
        assert_eq!(value["role"], "official");
        assert_eq!(value["owner"], "interface:one");
        assert_eq!(value["region"], "SZ");
        assert_eq!(value["service_region"], "SZ");
        let account = interface_import_scope_for_service(9, "official", "gz", "dg");
        let value = source_json(
            1,
            "source".into(),
            "rtp://239.1.1.2:5140",
            1,
            "IPTV-One",
            None,
            Some(&account),
        );
        assert_eq!(value["region"], "GZ");
        assert_eq!(value["service_region"], "DG");
        let mut list = vec![
            json!({"role": "manual"}),
            json!({"role": "supplement"}),
            value,
        ];
        list.sort_by_key(|v| source_role_rank(v));
        assert_eq!(source_role_rank(&list[0]), 0);
        assert_eq!(source_role_rank(&list[1]), 1);
        assert_eq!(source_role_rank(&list[2]), 2);
    }

    #[test]
    fn manual_regional_imports_are_supplements_and_cannot_claim_official() {
        assert!(manual_import_scope(None, Some("iptv"), None)
            .unwrap()
            .is_none());
        let s = manual_import_scope(Some("supplement"), Some("sz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (s.role.as_str(), s.owner.as_str(), s.region.as_str()),
            ("supplement", "manual:sz-list", "HZ")
        );
        assert_eq!(
            s.service_region, "HZ",
            "manual supplements default to their own origin region"
        );
        assert_eq!(
            manual_import_scope(None, None, Some("sz"))
                .unwrap()
                .unwrap()
                .owner,
            "manual:default"
        );
        assert!(manual_import_scope(Some("official"), Some("iptv"), Some("hz")).is_err());
        assert!(manual_import_scope(Some("supplement"), None, None).is_err());
        assert!(manual_import_scope(None, None, Some("bad region")).is_err());
    }

    #[test]
    fn duplicate_cleanup_never_deletes_foreign_or_legacy_sources() {
        let scope = ImportScope::normalized("official", "interface:one", "hz");
        let own =
            json!({"url": "rtp://239.1.1.1:5140", "role": "official", "owner": "interface:one"});
        let manual = json!({"url": "rtp://239.1.1.2:5140"});
        let other =
            json!({"url": "rtp://239.1.1.3:5140", "role": "official", "owner": "interface:two"});
        let json = |items: Vec<Value>| serde_json::to_string(&items).unwrap();
        assert!(surplus_is_owned_by_scope(
            &json(vec![own.clone()]),
            &scope,
            "iptv-one"
        ));
        assert!(surplus_is_owned_by_scope("[]", &scope, "iptv-one"));
        assert!(!surplus_is_owned_by_scope(
            &json(vec![own.clone(), manual]),
            &scope,
            "iptv-one"
        ));
        assert!(!surplus_is_owned_by_scope(
            &json(vec![other]),
            &scope,
            "iptv-one"
        ));
        assert!(!surplus_is_owned_by_scope("not-json", &scope, "iptv-one"));
    }
}

#[cfg(test)]
mod failover_policy_settings_tests {
    use super::super::{apply_failover_policy_flags, FailoverConfig, Value};

    #[test]
    fn policy_flags_default_off_and_round_trip_independently() {
        let mut cfg = FailoverConfig::default();
        assert!(!cfg.allow_supplement_failover);
        assert!(!cfg.allow_cross_operator_failover);

        let only_supplement: Value =
            serde_json::from_str(r#"{"allow_supplement_failover":true}"#).unwrap();
        assert!(apply_failover_policy_flags(
            &mut cfg,
            only_supplement.as_object().unwrap()
        ));
        assert!(cfg.allow_supplement_failover);
        assert!(!cfg.allow_cross_operator_failover);

        let only_cross: Value =
            serde_json::from_str(r#"{"allow_cross_operator_failover":true}"#).unwrap();
        assert!(apply_failover_policy_flags(
            &mut cfg,
            only_cross.as_object().unwrap()
        ));
        assert!(cfg.allow_supplement_failover);
        assert!(cfg.allow_cross_operator_failover);

        let disabled: Value =
            serde_json::from_str(r#"{"allow_supplement_failover":false}"#).unwrap();
        assert!(apply_failover_policy_flags(
            &mut cfg,
            disabled.as_object().unwrap()
        ));
        assert!(!cfg.allow_supplement_failover);
        assert!(cfg.allow_cross_operator_failover);

        let invalid: Value =
            serde_json::from_str(r#"{"allow_supplement_failover":"yes"}"#).unwrap();
        assert!(!apply_failover_policy_flags(
            &mut cfg,
            invalid.as_object().unwrap()
        ));
    }
}

#[cfg(test)]
mod source_rewrite_identity_tests {
    use super::super::*;
    use omni_core_logic::channel_manager::ChannelSource;

    fn source(id: u32, url: &str, role: &str, owner: &str, region: &str) -> ChannelSource {
        let mut s = ChannelSource::new(id, format!("source-{id}"), url.into(), id as u8);
        s.role = role.into();
        s.owner = owner.into();
        s.region = region.into();
        s
    }

    #[test]
    fn surviving_urls_keep_ids_and_active_identity_when_reordered() {
        let old = vec![
            source(7, "rtp://239.1.1.1:5140", "official", "interface:one", "HZ"),
            source(4, "rtp://239.1.1.2:5140", "supplement", "manual:hz", "HZ"),
        ];
        let urls = vec![
            "rtp://239.1.1.2:5140".to_string(),
            "rtp://239.1.1.9:5140".to_string(),
            "rtp://239.1.1.1:5140".to_string(),
        ];
        let (ids, active) = plan_rewritten_source_identity(&old, 0, &urls);
        assert_eq!(
            ids,
            vec![4, 8, 7],
            "fresh ids never collide with surviving ids"
        );
        assert_eq!(active, 2, "the active URL moved to position two");
    }

    #[test]
    fn removed_active_falls_back_without_inheriting_another_sources_health() {
        let old = vec![
            source(7, "rtp://239.1.1.1:5140", "official", "interface:one", "HZ"),
            source(4, "rtp://239.1.1.2:5140", "manual", "manual", ""),
        ];
        let (ids, active) =
            plan_rewritten_source_identity(&old, 1, &["rtp://239.1.1.1:5140".to_string()]);
        assert_eq!(ids, vec![7]);
        assert_eq!(active, 0);

        let (duplicate_ids, _) = plan_rewritten_source_identity(
            &old,
            0,
            &[
                "rtp://239.1.1.1:5140".to_string(),
                "rtp://239.1.1.1:5140".to_string(),
            ],
        );
        assert_eq!(
            duplicate_ids,
            vec![7, 8],
            "duplicate URLs are distinct sources"
        );
    }

    #[test]
    fn editorial_rewrite_preserves_provenance_and_labels_only_new_entries_manual() {
        let official = source(
            1,
            "rtp://239.1.1.1:5140",
            "official",
            "interface:iptv-1",
            "HZ",
        );
        let mut official = official;
        official.service_region = "DG".into();
        let scope = rewritten_source_scope(Some(&official)).unwrap();
        assert_eq!(
            (
                scope.role.as_str(),
                scope.owner.as_str(),
                scope.region.as_str()
            ),
            ("official", "interface:iptv-1", "HZ")
        );
        assert_eq!(scope.service_region, "DG");
        let mut legacy_region =
            ChannelSource::new(3, "legacy-region".into(), "rtp://239.1.1.3:5140".into(), 3);
        legacy_region.service_region = "DG".into();
        assert_eq!(
            rewritten_source_scope(Some(&legacy_region))
                .unwrap()
                .service_region,
            "DG"
        );

        let legacy = ChannelSource::new(2, "legacy".into(), "rtp://239.1.1.2:5140".into(), 2);
        assert!(
            rewritten_source_scope(Some(&legacy)).is_none(),
            "legacy remains untagged instead of being reassigned"
        );
        let added = rewritten_source_scope(None).unwrap();
        assert_eq!(
            (
                added.role.as_str(),
                added.owner.as_str(),
                added.region.as_str()
            ),
            ("manual", "manual", "")
        );
    }

    #[tokio::test]
    async fn metadata_locks_survive_official_refresh_until_explicitly_released() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-meta-locks-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope(7, "HZ");
        let import = |playlist: String| {
            let state = state.clone();
            let official = official.clone();
            async move {
                run_m3u_import(
                    &state,
                    parse_m3u(&playlist).unwrap(),
                    Some("iptv-7"),
                    true,
                    true,
                    Some(&official),
                )
                .await
                .unwrap();
            }
        };
        import(concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-logo=\"http://official/old.png\" group-title=\"官方组\",官方频道\n",
            "rtp://239.1.1.1:5140\n"
        ).to_string()).await;
        let id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '官方频道'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        sqlx::query(
            "UPDATE logical_channels SET name = '我的频道', group_name = '旧分组', logo = 'http://custom/logo.png', epg_channel_id = 'custom.epg', meta_locks = '[\"logo\",\"name\",\"tvg_id\"]' WHERE number = ?",
        )
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();

        import(concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-logo=\"http://official/new.png\" group-title=\"新官方组\",新官方名\n",
            "rtp://239.1.1.2:5140\n"
        ).to_string()).await;
        let row: (String, Option<String>, Option<String>, Option<String>, String, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks, sources FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(row.0, "我的频道");
        assert_eq!(
            row.1.as_deref(),
            Some("新官方组"),
            "an unlocked group is still refreshed"
        );
        assert_eq!(row.2.as_deref(), Some("http://custom/logo.png"));
        assert_eq!(row.3.as_deref(), Some("custom.epg"));
        assert_eq!(row.4, "[\"logo\",\"name\",\"tvg_id\"]");
        let sources: Vec<Value> = serde_json::from_str(&row.5).unwrap();
        assert_eq!(
            sources[0]["url"], "rtp://239.1.1.2:5140",
            "official source transport still refreshes"
        );

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "unlock_meta": ["name"] })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        import(concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"cctv1\" tvg-logo=\"http://official/newer.png\" group-title=\"更新官方组\",更新官方名\n",
            "rtp://239.1.1.3:5140\n"
        ).to_string()).await;
        let row: (String, Option<String>, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            row.0, "更新官方名",
            "released name follows the official snapshot again"
        );
        assert_eq!(row.1.as_deref(), Some("更新官方组"));
        assert_eq!(row.2.as_deref(), Some("http://custom/logo.png"));
        assert_eq!(row.3.as_deref(), Some("custom.epg"));
        assert_eq!(row.4, "[\"logo\",\"tvg_id\"]");

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn supplement_respects_metadata_locks_even_when_fields_are_empty() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-supplement-meta-locks-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let official = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(concat!(
                "#EXTM3U\n",
                "#EXTINF:-1 tvg-name=\"惠州综合\" tvg-logo=\"http://official/hz.png\" group-title=\"官方组\",惠州综合\n",
                "rtp://239.1.1.1:5140\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '惠州综合'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        // The user deliberately cleared optional fields and locked them. An
        // explicit lock must protect the empty value just like a custom value.
        sqlx::query(
            "UPDATE logical_channels SET group_name = NULL, logo = NULL, epg_channel_id = NULL, meta_locks = '[\"group\",\"logo\",\"tvg_id\"]' WHERE number = ?",
        )
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("hz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"1001\" tvg-logo=\"http://supp/logo.png\" group-title=\"补全组\",惠州综合高清\n",
            "rtp://239.9.1.1:5140\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let row: (String, Option<String>, Option<String>, Option<String>, String, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks, sources FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            row.0, "惠州综合",
            "the official name was non-empty and stays"
        );
        assert_eq!(
            row.1, None,
            "a locked empty group is not filled by a supplement"
        );
        assert_eq!(
            row.2, None,
            "a locked empty logo is not filled by a supplement"
        );
        assert_eq!(
            row.3, None,
            "a locked empty EPG id is not filled by a supplement"
        );
        let sources: Vec<Value> = serde_json::from_str(&row.5).unwrap();
        assert_eq!(
            sources.len(),
            2,
            "the supplement still contributes its stream"
        );
        assert_eq!(sources[1]["role"], "supplement");
        assert_eq!(sources[1]["url"], "rtp://239.9.1.1:5140");

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "unlock_meta": ["group", "logo", "tvg_id"] })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let row: (String, Option<String>, Option<String>, Option<String>, String) = sqlx::query_as(
            "SELECT name, group_name, logo, epg_channel_id, meta_locks FROM logical_channels WHERE number = ?",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(row.0, "惠州综合");
        assert_eq!(
            row.1.as_deref(),
            Some("补全组"),
            "released empty fields can be filled"
        );
        assert_eq!(row.2.as_deref(), Some("http://supp/logo.png"));
        assert_eq!(
            row.3.as_deref(),
            Some("惠州综合"),
            "a supplement still uses its canonical EPG identity"
        );
        assert_eq!(row.4, "[]");

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn metadata_lock_wire_format_accepts_only_known_fields() {
        assert_eq!(
            decode_meta_locks("[\"tvg_id\",\"bogus\",\"name\",\"name\"]"),
            vec!["name", "tvg_id"]
        );
        assert!(
            decode_meta_locks("[42]").is_empty(),
            "a malformed old value must not block refreshes"
        );
        assert!(decode_meta_locks("not json").is_empty());
        assert_eq!(
            encode_meta_locks(&["tvg_id".into(), "name".into(), "tvg_id".into()]),
            "[\"name\",\"tvg_id\"]"
        );
    }

    #[test]
    fn fcc_summary_and_legacy_owner_are_scoped_per_source() {
        let a = "rtp://239.1.1.1:5140?fcc=183.59.168.166:8027";
        let b = "rtp://239.2.1.1:5140?fcc=183.59.174.45:8128";
        let plain = "rtp://239.3.1.1:5140";
        assert_eq!(shared_multicast_fcc_label([a, a]), "183.59.168.166:8027");
        assert_eq!(
            shared_multicast_fcc_label([a, b]),
            "",
            "different servers have no shared summary"
        );
        assert_eq!(
            shared_multicast_fcc_label([a, plain]),
            "183.59.168.166:8027"
        );
        assert_eq!(shared_multicast_fcc_label([plain]), "");
        assert_eq!(
            shared_multicast_fcc_label(["http://example/a?fcc=1.2.3.4:5140"]),
            "",
            "a unicast HTTP query is not a multicast FCC summary"
        );
        let source = |role: &str, owner: &str, region: &str| {
            let mut source =
                omni_core_logic::channel_manager::ChannelSource::new(1, "x".into(), a.into(), 0);
            source.role = role.into();
            source.owner = owner.into();
            source.region = region.into();
            source
        };
        assert_eq!(
            source_fcc_owner_scope(&source("official", "interface:7", "HZ")),
            ("official".into(), "interface:7".into(), "hz".into())
        );
        assert_eq!(
            source_fcc_owner_scope(&source("supplement", "manual:hz-list", "HZ")),
            ("supplement".into(), "manual:hz-list".into(), "hz".into())
        );
        assert_eq!(
            source_fcc_owner_scope(&source("", "", "")),
            ("manual".into(), "manual".into(), String::new()),
            "legacy untagged manual sources share the explicit manual owner"
        );
    }

    #[tokio::test]
    async fn fcc_stays_on_each_source_and_legacy_restamp_rejects_mixed_owners() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-fcc-sources-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let fcc_a = "183.59.168.166:8027";
        let fcc_b = "183.59.174.45:8128";
        let official = interface_import_scope(7, "HZ");
        run_m3u_import(
            &state,
            parse_m3u(&format!(
                "#EXTM3U\n#EXTINF:-1 tvg-id=\"hzzh\",惠州综合\nrtp://239.1.1.1:5140?fcc={fcc_a}\n"
            ))
            .unwrap(),
            Some("iptv-7"),
            true,
            true,
            Some(&official),
        )
        .await
        .unwrap();
        let supplement = manual_import_scope(Some("supplement"), Some("hz-list"), Some("hz"))
            .unwrap()
            .unwrap();
        run_m3u_import(
            &state,
            parse_m3u(&format!(
                "#EXTM3U\n#EXTINF:-1 tvg-id=\"1001\",惠州综合高清\nrtp://239.2.1.1:5140?fcc={fcc_b}\n"
            ))
            .unwrap(),
            Some("hz-list"),
            true,
            true,
            Some(&supplement),
        )
        .await
        .unwrap();
        let id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '惠州综合'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let stored = || async {
            sqlx::query_as::<_, (Option<String>, String)>(
                "SELECT fcc_server, sources FROM logical_channels WHERE number = ?",
            )
            .bind(id)
            .fetch_one(&state.db)
            .await
            .unwrap()
        };
        let source_urls = |raw: &str| -> Vec<String> {
            serde_json::from_str::<Vec<Value>>(raw)
                .unwrap()
                .into_iter()
                .map(|v| v["url"].as_str().unwrap().to_string())
                .collect()
        };
        let (summary, raw) = stored().await;
        assert_eq!(
            summary.as_deref(),
            Some(""),
            "different source FCCs cannot share a channel summary"
        );
        assert_eq!(
            source_urls(&raw)
                .iter()
                .filter_map(|u| crate::iptv_interface::fcc_from_url(u))
                .collect::<Vec<_>>(),
            vec![fcc_a, fcc_b]
        );

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "group": "刷新后的分组" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let (summary, raw) = stored().await;
        assert_eq!(summary.as_deref(), Some(""));
        assert_eq!(
            source_urls(&raw)
                .iter()
                .filter_map(|u| crate::iptv_interface::fcc_from_url(u))
                .collect::<Vec<_>>(),
            vec![fcc_a, fcc_b],
            "an ordinary PATCH must leave each source's own FCC untouched"
        );

        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "fcc_server": "203.0.113.9:8027" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (summary, raw) = stored().await;
        assert_eq!(
            summary.as_deref(),
            Some(""),
            "a rejected legacy write must not change the summary"
        );
        assert_eq!(
            source_urls(&raw)
                .iter()
                .filter_map(|u| crate::iptv_interface::fcc_from_url(u))
                .collect::<Vec<_>>(),
            vec![fcc_a, fcc_b],
            "a rejected legacy write must not restamp either owner"
        );

        // Legacy single-owner manual channels keep the explicit write contract,
        // including clearing every multicast fcc when the user sends "".
        let plain = ImportScope::normalized("manual", "manual:single", "");
        run_m3u_import(
            &state,
            parse_m3u(
                "#EXTM3U\n#EXTINF:-1 tvg-id=\"manual-one\",单来源频道\nrtp://239.3.1.1:5140\n",
            )
            .unwrap(),
            Some("manual-one"),
            true,
            true,
            Some(&plain),
        )
        .await
        .unwrap();
        let plain_id: i64 =
            sqlx::query_scalar("SELECT number FROM logical_channels WHERE name = '单来源频道'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let response = update_channel_meta(
            State(state.clone()),
            Path(plain_id as u32),
            Json(json!({ "fcc_server": "203.0.113.10:8027" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let plain_row: (Option<String>, String) =
            sqlx::query_as("SELECT fcc_server, sources FROM logical_channels WHERE number = ?")
                .bind(plain_id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(plain_row.0.as_deref(), Some("203.0.113.10:8027"));
        assert_eq!(
            source_urls(&plain_row.1),
            vec!["rtp://239.3.1.1:5140?fcc=203.0.113.10:8027"]
        );
        let response = update_channel_meta(
            State(state.clone()),
            Path(plain_id as u32),
            Json(json!({ "fcc_server": "" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let plain_row: (Option<String>, String) =
            sqlx::query_as("SELECT fcc_server, sources FROM logical_channels WHERE number = ?")
                .bind(plain_id)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(plain_row.0.as_deref().unwrap_or(""), "");
        assert_eq!(source_urls(&plain_row.1), vec!["rtp://239.3.1.1:5140"]);

        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn manual_logo_edit_invalidates_only_a_changed_logo_registry_row() {
        use axum::response::IntoResponse;
        use omni_core_logic::settings::Settings;

        let path = std::env::temp_dir().join(format!(
            "omni-logo-edit-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        );
        let id = 42_i64;
        let old_logo = "http://provider.example/old.png";
        let new_logo = "http://manual.example/new.png";
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, logo) VALUES ('ch_42', '测试频道', ?, ?)",
        )
        .bind(id)
        .bind(old_logo)
        .execute(&state.db)
        .await
        .unwrap();

        let seed_registry = || async {
            sqlx::query(
                "INSERT OR REPLACE INTO logo_registry (channel_pk, std_key, status, src_url, bytes) \
                 VALUES (?, '测试频道', 'ok', ?, 123)",
            )
            .bind(id)
            .bind(old_logo)
            .execute(&state.db)
            .await
            .unwrap();
        };
        let registry_rows = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM logo_registry WHERE channel_pk = ?")
                .bind(id)
                .fetch_one(&state.db)
                .await
                .unwrap()
        };
        let logo_column = || async {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT logo FROM logical_channels WHERE number = ?",
            )
            .bind(id)
            .fetch_one(&state.db)
            .await
            .unwrap()
        };

        // Editing another field must not throw away a healthy registry row.
        seed_registry().await;
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "group": "测试分组" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(registry_rows().await, 1);

        // Resending the same logo (as the full metadata form does) is not a change.
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "logo": old_logo })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(registry_rows().await, 1);
        assert_eq!(logo_column().await.as_deref(), Some(old_logo));

        // A real logo edit clears the stale derived row so the next logo pass
        // re-evaluates the new URL (even when the old row said "ok").
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "logo": new_logo })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(logo_column().await.as_deref(), Some(new_logo));
        assert_eq!(registry_rows().await, 0);

        // Clearing a previously healthy logo also drops its registry row.
        seed_registry().await;
        let response = update_channel_meta(
            State(state.clone()),
            Path(id as u32),
            Json(json!({ "logo": "" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(logo_column().await, None);
        assert_eq!(registry_rows().await, 0);

        drop(state);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod keyed_hls_tests {
    use super::super::*;
    use crate::playback_catalog::{keyed_target, merge_keyed_query, merge_keyed_query_for_subpath};
    use axum::http::HeaderMap;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    async fn spawn_mock_hls() -> (u16, Arc<StdMutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let seen2 = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let seen = Arc::clone(&seen2);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    seen.lock().unwrap().push(target.clone());
                    let path = target.split('?').next().unwrap_or("/");
                    let (status, ctype, body): (&str, &str, Vec<u8>) = match path {
                        "/hls/index.m3u8" => (
                            "200 OK",
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.0,\nseg1.ts?token=SEGTOKEN\n"
                                .to_vec(),
                        ),
                        "/hls/seg1.ts" => ("200 OK", "video/mp2t", vec![0x47u8; 1880]),
                        _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                    };
                    let head = format!(
                        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        status,
                        ctype,
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (port, seen)
    }

    async fn build_state_with_hls(port: u16) -> (Arc<AppState>, String, String) {
        use crate::state::AppState;
        use omni_core_logic::settings::Settings;
        use omni_core_network::{ChannelCfg, ChannelRegistry, PlaybackLookup, SourcePolicy};
        let path = std::env::temp_dir().join(format!(
            "omni-keyed-hls-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        let url = format!(
            "http://127.0.0.1:{}/hls/index.m3u8?accountinfo=UPSTREAMACCOUNT",
            port
        );
        let catchup = format!(
            "{}&playseek=${{(b)yyyyMMddHHmmss}}-${{(e)yyyyMMddHHmmss}}",
            url
        );
        let sources = serde_json::json!([{
            "id": 1,
            "name": "单播-高清-50fps",
            "url": url,
            "priority": 1,
            "role": "official",
            "catchup": "default",
            "catchup_source": catchup,
            "catchup_days": 7,
            "extra": {"tag": "单播-高清-50fps"}
        }])
        .to_string();
        sqlx::query(
            "INSERT INTO logical_channels (channel_id, name, number, epg_channel_id, sources, active_source)
             VALUES ('hls', 'HLS测试', 42, 'HLSTEST', ?, 0)",
        )
        .bind(&sources)
        .execute(&pool)
        .await
        .unwrap();
        let mut settings = Settings::default();
        settings.playback.symbolic_enabled = true;
        settings.network.unicast_interface = None;
        // The fixture deliberately uses a loopback HTTP upstream.
        settings.network.upstream_private_allowlist = vec!["127.0.0.1/32".into()];
        let state = Arc::new(
            AppState::new(
                pool,
                Arc::new(settings),
                "127.0.0.1:0".into(),
                Arc::new(ChannelRegistry::new(ChannelCfg::new(None, 0, 0, 0))),
                Arc::new(SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                PlaybackLookup::new(),
            )
            .await,
        );
        let snap = state.playback_catalog.snapshot();
        let routes = snap.channels.get("HLSTEST").expect("channel routes");
        let sk = routes.default_source.clone().expect("source key");
        (state, url, sk)
    }

    #[tokio::test]
    async fn keyed_hls_proxies_playlist_and_segments_with_credentials_and_replay_marker() {
        let (port, seen) = spawn_mock_hls().await;
        let (state, url, source_key) = build_state_with_hls(port).await;
        let snap = state.playback_catalog.snapshot();
        let src = snap.source_for_url(42, &url).expect("source record");
        let proof = src.effective_profile(&state.settings);
        let cfg = proof.as_config(state.settings.timeshift.enabled);
        let prefix = format!("/play/HLSTEST/{}", source_key);

        // ---- live playlist request ----
        let target = keyed_target(&src, Some(""), &cfg);
        assert!(!target.replay);
        let upstream_path = keyed_subpath_to_upstream("index.m3u8", &target.path);
        assert_eq!(upstream_path, "/hls/index.m3u8");
        let merged = merge_keyed_query_for_subpath(&target.fixed_query, Some(""), &cfg);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: upstream_path.clone(),
            replay: false,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: upstream_path.clone(),
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("playlist response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(&format!("{}/seg1.ts?token=SEGTOKEN", prefix)),
            "segment must stay under the key prefix: {text}"
        );

        // ---- segment request with per-segment token ----
        let target = keyed_target(&src, Some(""), &cfg);
        let upstream_seg = keyed_subpath_to_upstream("seg1.ts", &target.path);
        assert_eq!(upstream_seg, "/hls/seg1.ts");
        let merged =
            merge_keyed_query_for_subpath(&target.fixed_query, Some("token=SEGTOKEN"), &cfg);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: upstream_seg.clone(),
            replay: false,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: upstream_seg,
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("segment response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let seg = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        assert_eq!(seg.len(), 1880);
        {
            let seen = seen.lock().unwrap();
            let idx = seen.iter().find(|s| s.starts_with("/hls/index.m3u8"));
            let idx = idx.expect("playlist upstream request");
            assert!(idx.contains("accountinfo=UPSTREAMACCOUNT"), "{idx}");
            let seg_req = seen
                .iter()
                .find(|s| s.starts_with("/hls/seg1.ts"))
                .expect("segment upstream request");
            assert!(seg_req.contains("accountinfo=UPSTREAMACCOUNT"), "{seg_req}");
            assert!(seg_req.contains("token=SEGTOKEN"), "{seg_req}");
        }

        // ---- catch-up playlist request (replay base) ----
        let client_q = "playseek=20261223200000-20261223200500";
        let target = keyed_target(&src, Some(client_q), &cfg);
        assert!(target.replay, "seek query must select the replay base");
        let merged = merge_keyed_query(&target.fixed_query, Some(client_q), &cfg);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: target.path.clone(),
            replay: true,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: target.path.clone(),
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("catch-up playlist response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(&format!("{}/seg1.ts?__r=1&token=SEGTOKEN", prefix)),
            "replay playlist children keep the marker: {text}"
        );

        // ---- catch-up segment request (`__r=1` keeps the replay base) ----
        let client_q = "__r=1&token=SEGTOKEN";
        let target = effective_target_for(&src, client_q, &cfg);
        assert!(target.replay);
        let merged = merge_keyed_query_for_subpath(&target.fixed_query, Some(client_q), &cfg);
        assert!(
            !merged.contains("__r"),
            "marker must stay internal: {merged}"
        );
        let upstream_seg = keyed_subpath_to_upstream("seg1.ts", &target.path);
        let base = upstream::RewriteBase::Keyed {
            prefix: prefix.clone(),
            authority: format!("127.0.0.1:{}", port),
            base_dir: dirname_upstream(&target.path),
            playlist_path: upstream_seg.clone(),
            replay: target.replay,
        };
        let pre = KeyedUnicastPre {
            host: target.host.clone(),
            port: target.port,
            path: upstream_seg,
            profile: proof.clone(),
            binding: Some((42, 0)),
            rewrite_base: Some(base),
        };
        let resp = http_proxy_inner(
            state.clone(),
            None,
            Some(merged),
            HeaderMap::new(),
            Some(pre),
        )
        .await
        .unwrap_or_else(|e| panic!("catch-up segment response: {:?}", e.error));
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = axum::body::to_bytes(resp.into_body(), 1_000_000)
            .await
            .unwrap();
    }
    #[test]
    fn proxy_log_redaction_masks_operator_credentials() {
        assert_eq!(
            redact_query_for_log("?rrsip=1.2.3.4&accountinfo=SECRET&tenantId=8601"),
            "?rrsip=1.2.3.4&accountinfo=***&tenantId=8601"
        );
        assert_eq!(
            redact_url_for_log("rtsp://gw:554/live.smil?accountinfo=SECRET&playseek=1"),
            "rtsp://gw:554/live.smil?accountinfo=***&playseek=1"
        );
        assert_eq!(
            redact_url_for_log("http://gw/live.ts?token=abc&sign=xyz&foo=1"),
            "http://gw/live.ts?token=***&sign=***&foo=1"
        );
        assert_eq!(redact_query_for_log(""), "");
        assert_eq!(
            redact_url_for_log("http://gw/no-query"),
            "http://gw/no-query"
        );
    }
}

#[cfg(test)]
mod config_field_keys_tests {
    use super::super::*;

    /// The console's network form sends every stream-guard field that
    /// `GET /api/config/file/fields` exposes; they must be accepted by the
    /// PUT whitelist or saving settings fails with "不支持键".
    #[test]
    fn network_whitelist_accepts_stream_guard_fields() {
        for key in [
            "stream_idle_timeout_secs",
            "stream_slow_min_kbps",
            "stream_slow_grace_secs",
            "multicast_ttl",
            "igmp_leave_delay_ms",
            "upstream_referer",
        ] {
            assert!(
                NETWORK_FIELD_KEYS.contains(&key),
                "network field whitelist is missing {key}"
            );
        }
    }
}

#[cfg(test)]
mod m3u_twin_merge_tests {
    use super::super::*;
    use omni_core_logic::settings::Settings;

    async fn test_state(tag: &str) -> Arc<AppState> {
        let path = std::env::temp_dir().join(format!(
            "omni-twin-{}-{}-{}.db",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cfg = omni_core_logic::database::DatabaseConfig::sqlite(path.to_str().unwrap());
        let pool = omni_core_logic::database::create_pool(&cfg).await.unwrap();
        omni_core_logic::database::run_migrations(&pool)
            .await
            .unwrap();
        Arc::new(
            AppState::new(
                pool,
                Arc::new(Settings::default()),
                "127.0.0.1:0".into(),
                Arc::new(omni_core_network::ChannelRegistry::new(
                    omni_core_network::ChannelCfg::new(None, 0, 0, 0),
                )),
                Arc::new(omni_core_network::SourcePolicy::new()),
                crate::log_filter::DynLevelFilter::new("error"),
                String::new(),
                omni_core_network::PlaybackLookup::new(),
            )
            .await,
        )
    }

    /// A manual M3U whose unicast twin carries a `-u` tvg-id suffix must group
    /// into ONE channel with both sources (same as an operator capture whose
    /// sources share one tvg-id), not two separate multicast/unicast channels.
    #[tokio::test]
    async fn manual_m3u_merges_multicast_and_unicast_twin_into_one_channel() {
        let state = test_state("merge").await;
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"201500000063\" tvg-name=\"CCTV1\" group-title=\"央视\" tvg-source=\"组播\",CCTV1\n",
            "rtp://239.76.253.151:9000?fcc=124.232.149.47:15970\n",
            "#EXTINF:-1 tvg-id=\"201500000063-u\" tvg-name=\"CCTV1\" group-title=\"央视\" tvg-source=\"单播\",CCTV1\n",
            "http://124.232.231.172:8089/000000002000/201500000063/index.m3u8?zte_offset=30&ispcode=2\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            None,
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let rows: Vec<(i64, String, Option<String>, String)> = sqlx::query_as(
            "SELECT number, name, epg_channel_id, sources FROM logical_channels ORDER BY number",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "multicast and unicast twin must merge");
        assert_eq!(rows[0].1, "CCTV1");
        assert_eq!(
            rows[0].2.as_deref(),
            Some("201500000063"),
            "the merged channel keeps the base tvg-id, not the -u twin"
        );
        let sources: Vec<Value> = serde_json::from_str(&rows[0].3).unwrap();
        assert_eq!(sources.len(), 2);
        assert!(sources[0]["url"].as_str().unwrap().starts_with("rtp://"));
        assert!(sources[1]["url"].as_str().unwrap().starts_with("http://"));

        // Re-importing the same list is idempotent: still one channel, two sources.
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            None,
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let (n, src): (i64, String) =
            sqlx::query_as("SELECT COUNT(*), COALESCE(MAX(sources), '[]') FROM logical_channels")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(n, 1);
        assert_eq!(serde_json::from_str::<Vec<Value>>(&src).unwrap().len(), 2);
    }

    /// A unicast line listed first still yields the base tvg-id after the
    /// multicast line joins it.
    #[tokio::test]
    async fn unicast_first_still_uses_the_base_tvg_id() {
        let state = test_state("order").await;
        let playlist = concat!(
            "#EXTM3U\n",
            "#EXTINF:-1 tvg-id=\"201500000063-u\" tvg-name=\"CCTV1\",CCTV1\n",
            "http://124.232.231.172:8089/000000002000/201500000063/index.m3u8\n",
            "#EXTINF:-1 tvg-id=\"201500000063\" tvg-name=\"CCTV1\",CCTV1\n",
            "rtp://239.76.253.151:9000\n"
        );
        run_m3u_import(
            &state,
            parse_m3u(playlist).unwrap(),
            None,
            true,
            false,
            None,
        )
        .await
        .unwrap();
        let rows: Vec<(String, Option<String>, String)> =
            sqlx::query_as("SELECT name, epg_channel_id, sources FROM logical_channels")
                .fetch_all(&state.db)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1.as_deref(), Some("201500000063"));
        assert_eq!(
            serde_json::from_str::<Vec<Value>>(&rows[0].2)
                .unwrap()
                .len(),
            2
        );
    }
}

#[cfg(test)]
mod source_meta_tests {
    use super::super::*;
    use std::collections::BTreeMap;

    #[test]
    fn manual_label_edits_and_numeric_probe_extras_round_trip() {
        let mut meta = SourceMeta {
            extra: BTreeMap::from([
                ("width".to_string(), "1920".to_string()),
                ("height".to_string(), "1080".to_string()),
                ("fps".to_string(), "25.0".to_string()),
                ("codec".to_string(), "h264".to_string()),
            ]),
            ..Default::default()
        };
        apply_label_override(&mut meta, "单播-HD-50fps");
        assert_eq!(
            meta.extra.get("tag").map(String::as_str),
            Some("单播-HD-50fps")
        );
        assert_eq!(meta.extra.get("quality").map(String::as_str), Some("HD"));

        let mut obj = json!({});
        meta.write_into(&mut obj);
        // Known numeric probe fields stay JSON numbers after a PATCH rewrite;
        // the retired legacy fps metric is never written back.
        assert_eq!(obj["extra"]["width"], json!(1920));
        assert_eq!(obj["extra"]["height"], json!(1080));
        assert!(obj["extra"].get("fps").is_none(), "{obj}");
        assert_eq!(obj["extra"]["tag"], json!("单播-HD-50fps"));
        assert_eq!(obj["extra"]["quality"], json!("HD"));

        apply_label_override(&mut meta, "  ");
        assert!(!meta.extra.contains_key("tag"));
        assert!(!meta.extra.contains_key("quality"));
        assert_eq!(meta.extra.get("width").map(String::as_str), Some("1920"));
    }
}

#[cfg(test)]
mod legacy_egress_url_tests {
    use super::super::strip_legacy_egress_from_url;

    #[test]
    fn strips_iface_prefix_and_fcc_iface_but_keeps_fcc_server() {
        assert_eq!(
            strip_legacy_egress_from_url(
                "rtp://pppoe-IPTV@239.77.0.86:5146?fcc=183.59.168.166:8027&fcc_iface=pppoe-IPTV"
            )
            .as_deref(),
            Some("rtp://239.77.0.86:5146?fcc=183.59.168.166:8027")
        );
        assert_eq!(
            strip_legacy_egress_from_url("rtp://eth1@239.1.1.1:5146").as_deref(),
            Some("rtp://239.1.1.1:5146")
        );
        assert_eq!(
            strip_legacy_egress_from_url("rtp://239.1.1.1:5146?fcc_iface=eth2").as_deref(),
            Some("rtp://239.1.1.1:5146")
        );
        // Clean URLs and non-multicast URLs are left alone.
        assert_eq!(
            strip_legacy_egress_from_url("rtp://239.1.1.1:5146?fcc=1.2.3.4:8027"),
            None
        );
        assert_eq!(
            strip_legacy_egress_from_url("rtsp://user@10.0.0.1/live"),
            None
        );
    }
}

#[cfg(test)]
mod legacy_group_tests {
    use super::super::migrate_legacy_groups;
    use omni_core_logic::database::{create_pool, run_migrations, DatabaseConfig};

    #[tokio::test]
    async fn migrates_legacy_hunan_groups_and_respects_locks() {
        let pool = create_pool(&DatabaseConfig::sqlite(":memory:"))
            .await
            .expect("pool");
        run_migrations(&pool).await.expect("migrations");
        for (id, name, group, locks) in [
            ("a", "湖南卫视", "湖南", "[]"),
            ("b", "湖南都市", "湖南", "[]"),
            ("c", "常德新闻综合", "市级台", "[]"),
            ("d", "宁乡综合", "县级台", "[]"),
            ("e", "央视台球", "数字付费", "[]"),
            ("f", "广东4K", "4K/超高清", "[]"),
            ("g", "翡翠台", "港台", "[]"),
            ("h", "卡酷少儿", "少儿", "[]"),
            ("i", "自定义台", "我的分组", "[]"),
            ("j", "锁定台", "县级台", "[\"group\"]"),
        ] {
            sqlx::query(
                "INSERT INTO logical_channels (channel_id, name, number, group_name, meta_locks)
                 VALUES (?1, ?2, (SELECT COALESCE(MAX(number), 0) + 1 FROM logical_channels), ?3, ?4)",
            )
            .bind(id)
            .bind(name)
            .bind(group)
            .bind(locks)
            .execute(&pool)
            .await
            .expect("seed");
        }
        let changed = migrate_legacy_groups(&pool).await;
        assert_eq!(changed, 8);
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT name, group_name FROM logical_channels ORDER BY number")
                .fetch_all(&pool)
                .await
                .expect("rows");
        let map: std::collections::HashMap<_, _> = rows.into_iter().collect();
        assert_eq!(map["湖南卫视"], "卫视");
        assert_eq!(map["湖南都市"], "地方台");
        assert_eq!(map["常德新闻综合"], "地方台");
        assert_eq!(map["宁乡综合"], "地方台");
        assert_eq!(map["央视台球"], "体育频道");
        assert_eq!(map["广东4K"], "4K频道");
        assert_eq!(map["翡翠台"], "地方台");
        assert_eq!(map["卡酷少儿"], "少儿频道");
        assert_eq!(map["自定义台"], "我的分组");
        assert_eq!(map["锁定台"], "县级台");
        // Idempotent on the second run.
        assert_eq!(migrate_legacy_groups(&pool).await, 0);
    }
}
