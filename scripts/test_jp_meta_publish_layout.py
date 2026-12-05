#!/usr/bin/env python3
from __future__ import annotations

import re
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
JP = ROOT / "deploy" / "jp_meta"
EL01 = ROOT / "deploy" / "crypto_cta_manager"


class JpMetaPublishLayoutTests(unittest.TestCase):
    def test_jp_meta_paths_are_ubuntu_not_el01(self) -> None:
        toml = (JP / "cta-manager.toml").read_text(encoding="utf-8")
        web = (JP / "crypto-cta-manager-web.service").read_text(encoding="utf-8")
        exec_unit = (JP / "exec-config.service").read_text(encoding="utf-8")
        fragment = (JP / "nginx-locations.fragment.txt").read_text(encoding="utf-8")
        installer = (ROOT / "scripts" / "install_postgresql_cta_jp_meta.sh").read_text(
            encoding="utf-8"
        )

        for text in (toml, web, exec_unit, fragment, installer):
            self.assertNotIn("/home/el01/", text)
            self.assertNotIn("15432", text)

        self.assertIn('rocksdb_path = "/home/ubuntu/crypto_cta_manager/db"', toml)
        source_enabled = re.findall(
            r'^id = "binance_exec_trade0(\d)"\n(?:.*\n){0,8}?enabled = (true|false)$',
            toml,
            re.M,
        )
        self.assertCountEqual(
            source_enabled,
            [(str(index), "true") for index in range(1, 7)],
            "jp-meta exposes its six provisioned Exec sources",
        )
        self.assertIn("WorkingDirectory=/home/ubuntu/crypto_cta_manager", web)
        self.assertNotIn("Requires=postgresql.service", web)
        self.assertIn("--bind 127.0.0.1:18201", web)
        self.assertIn("--port 18161", exec_unit)
        self.assertIn("--env-name binance_exec_trade01", exec_unit)
        self.assertNotIn("config-write.env", web)
        self.assertNotIn("config-write.env", exec_unit)
        self.assertNotIn("order-parameter-token-file", exec_unit)
        self.assertNotIn("Requires=redis-server.service", exec_unit)
        self.assertIn("/manager/api/", fragment)
        self.assertIn(
            "/manager/ external:/etc/nginx/snippets/crypto_cta_manager.conf",
            fragment,
        )
        self.assertNotIn("/exec_trade01/", fragment)
        self.assertIn("EXPECTED_USER=\"ubuntu\"", installer)
        self.assertIn("127.0.0.1:5432", installer)

        snippet = (JP / "crypto-cta-nginx-snippet.conf").read_text(encoding="utf-8")
        self.assertNotIn("/home/el01/", snippet)
        self.assertIn("root /home/ubuntu/crypto_cta_manager/webroot;", snippet)
        self.assertIn("try_files $uri $uri/ /manager/index.html;", snippet)
        self.assertIn("location /exec_trade04/", snippet)
        self.assertIn("location /exec_trade04/config/", snippet)
        self.assertIn("auth_request /manager-auth/exec_trade04;", snippet)
        # Live JP gateway prefixes; reinstalling the snippet must not drop any of them.
        for prefix, source_id in (
            ("trade06", "binance_exec_rx01"),
            ("trade07", "binance_exec_rx03"),
            ("okex01", "okex_exec_trade01"),
            ("binance_spread01", "binance_exec_spread01"),
            ("trade11", "binance_exec_sbh11"),
            ("trade12", "binance_exec_sbh12"),
            ("trade27", "binance_exec_lgq_rx02_27"),
        ):
            self.assertIn(f"location /exec_{prefix}/ {{", snippet)
            self.assertIn(f"location /exec_{prefix}/config/ {{", snippet)
            block = snippet.split(f"location = /manager-auth/exec_{prefix} {{", 1)[1]
            self.assertIn(f"X-CTA-Source-ID {source_id};", block.split("}", 1)[0])
        self.assertNotIn("/exec_trade05", snippet)

    def test_el01_layout_stays_on_el01_paths(self) -> None:
        toml = (EL01 / "cta-manager.toml").read_text(encoding="utf-8")
        nginx = (EL01 / "nginx.conf").read_text(encoding="utf-8")
        web = (EL01 / "crypto-cta-manager-web.service").read_text(encoding="utf-8")
        self.assertIn("/home/el01/crypto_cta_manager", toml)
        self.assertIn("WorkingDirectory=/home/el01/crypto_cta_manager", web)
        self.assertNotIn("config-write.env", web)
        self.assertNotIn("write_token_env", toml)
        self.assertNotIn("/home/ubuntu/", toml)
        self.assertNotIn("/home/ubuntu/", web)
        source_enabled = re.findall(
            r'^id = "binance_exec_trade0(\d)"\n(?:.*\n){0,8}?enabled = (true|false)$',
            toml,
            re.M,
        )
        source_states = dict(source_enabled)
        for source in ("1", "2", "3", "4"):
            self.assertEqual(source_states[source], "true")
        self.assertEqual(source_states["5"], "false")
        self.assertIn('alias = "Dzy2025B1"', toml)
        self.assertIn('alias = "prc"', toml)
        trade04 = toml.split('id = "binance_exec_trade04"', 1)[1].split(
            "[[sources]]", 1
        )[0]
        self.assertIn("maker_fee_rate = 0.0001", trade04)
        self.assertIn("taker_fee_rate = 0.0003", trade04)
        self.assertIn("server 127.0.0.1:10045;", nginx)
        self.assertIn("location /exec_trade05/", nginx)

    def test_jp_meta_trade01_alias_is_local_to_that_host(self) -> None:
        jp = (JP / "cta-manager.toml").read_text(encoding="utf-8")
        el01 = (EL01 / "cta-manager.toml").read_text(encoding="utf-8")
        self.assertIn('alias = "prc_cta_01"', jp)
        self.assertNotIn("prc_cta_01", el01)
        self.assertIn('alias = "shaokai"', el01)
        self.assertNotIn("shaokai", jp)

    def test_deploy_script_keeps_hosts_independent(self) -> None:
        script = (ROOT / "scripts" / "deploy_host.sh").read_text(encoding="utf-8")
        self.assertIn('--target el01|jp-meta', script)
        self.assertIn('SSH_HOST="cta_exec"', script)
        self.assertIn('SSH_HOST="jp-meta-elvpn"', script)
        self.assertIn("/home/el01/crypto_cta_manager", script)
        self.assertIn("/home/ubuntu/crypto_cta_manager", script)
        self.assertIn("cta-manager.toml.template", script)
        self.assertIn("RESTART_NGINX=0", script)
        self.assertIn("cargo clean -p crypto_cta_manager", script)
        self.assertIn("cargo build --locked --release --bin cta_web", script)
        self.assertIn("cargo metadata --no-deps --format-version 1", script)
        self.assertIn('"$LOCAL_RELEASE_DIR/cta_web"', script)
        self.assertNotIn('$ROOT/target/release', script)
        self.assertIn('readlink -f "$ROOT/target"', script)
        self.assertIn("repository target mismatch", script)
        self.assertIn("sha256sum -c", script)
        self.assertIn("RELEASE-MANIFEST.txt", script)
        self.assertIn("cta_web.next.${STAMP}", script)
        self.assertIn("frontend/dist/", script)


if __name__ == "__main__":
    unittest.main()
