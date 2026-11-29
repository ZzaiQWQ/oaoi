import contextlib
import io
import pathlib
import tempfile
import unittest
from unittest.mock import Mock, patch

import scrape_mcmod


class ScrapeRecoveryTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="oaoi_scrape_test_")
        self.addCleanup(self.temp.cleanup)
        self.root = pathlib.Path(self.temp.name).resolve()
        self.assertEqual(self.root.parent, pathlib.Path(tempfile.gettempdir()).resolve())
        self.output = self.root / "data.txt"
        self.progress = self.root / "progress.txt"
        self.paths = patch.multiple(scrape_mcmod, OUTPUT_FILE=str(self.output), PROGRESS_FILE=str(self.progress))
        self.paths.start()
        self.addCleanup(self.paths.stop)

    def test_corrupt_progress_preserves_existing_output(self):
        self.output.write_text("旧模组|中文名|Mod\n", encoding="utf-8")
        for value in ("损坏", "0", "-1"):
            self.progress.write_text(value, encoding="utf-8")
            with self.subTest(value=value), self.assertRaises(RuntimeError):
                scrape_mcmod.main()
            self.assertEqual(self.output.read_text(encoding="utf-8"), "旧模组|中文名|Mod\n")

    def test_progress_without_output_cannot_skip_pages(self):
        self.progress.write_text("12", encoding="utf-8")
        with self.assertRaises(RuntimeError):
            scrape_mcmod.get_start_page()

    def test_overlapping_run_leaves_output_and_progress_with_current_owner(self):
        self.output.write_text("旧模组|中文名|Mod\n", encoding="utf-8")
        self.progress.write_text("12", encoding="utf-8")
        with scrape_mcmod.claim_output_lock(self.progress):
            with patch.object(scrape_mcmod.requests, "Session") as session:
                with self.assertRaisesRegex(RuntimeError, "输出锁"):
                    scrape_mcmod.main()
                session.assert_not_called()
        self.assertEqual(self.output.read_text(encoding="utf-8"), "旧模组|中文名|Mod\n")
        self.assertEqual(self.progress.read_text(encoding="utf-8"), "12")
        with scrape_mcmod.claim_output_lock(self.progress):
            pass

    def test_restart_without_progress_and_failed_network_keeps_output(self):
        self.output.write_text("旧模组|中文名|Mod\n", encoding="utf-8")
        session = Mock()
        session.get.side_effect = RuntimeError("模拟网络失败")
        # 所有网络和等待都替换为本地桩，验证首次请求失败前不会清空旧数据。
        with patch.object(scrape_mcmod.requests, "Session", return_value=session), patch.object(scrape_mcmod.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(scrape_mcmod.main(), 1)
        self.assertEqual(self.output.read_text(encoding="utf-8"), "旧模组|中文名|Mod\n")
        self.assertEqual(self.progress.read_text(encoding="utf-8"), "1")
        self.assertEqual(session.get.call_count, 3)

    def test_resume_past_old_last_page_until_valid_empty_page(self):
        self.output.write_text("已有|中文名|Mod\n", encoding="utf-8")
        self.progress.write_text("798", encoding="utf-8")
        session = Mock()
        session.get.side_effect = [
            Mock(status_code=200, text='<div class="modlist-block"><div class="title"><p class="name"><a>[新]新版模组</a></p></div></div>'),
            Mock(status_code=200, text='<div class="modlist-empty">暂无相关模组</div>'),
        ]
        with patch.object(scrape_mcmod.requests, "Session", return_value=session), patch.object(scrape_mcmod.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
            self.assertIsNone(scrape_mcmod.main())
        self.assertTrue(session.get.call_args_list[0].args[0].endswith("page=798"))
        self.assertTrue(session.get.call_args_list[1].args[0].endswith("page=799"))
        self.assertEqual(self.output.read_text(encoding="utf-8"), "已有|中文名|Mod\n新|新版模组|\n")
        self.assertFalse(self.progress.exists())

    def test_resume_repeated_page_keeps_both_legacy_and_current_checkpoint(self):
        old = '<div class="modlist-block"><div class="title"><p class="name"><a>[旧]已有</a></p></div></div>'
        previous = scrape_mcmod.page_fingerprint([("旧", "已有", "")])
        self.output.write_text("旧|已有|\n", encoding="utf-8")
        for checkpoint in ("12", f"12\n{previous}"):
            with self.subTest(checkpoint=checkpoint):
                self.progress.write_text(checkpoint, encoding="utf-8")
                session = Mock()
                session.get.side_effect = [
                    Mock(status_code=200, text=old), Mock(status_code=200, text=old),
                ]
                with patch.object(scrape_mcmod.requests, "Session", return_value=session), patch.object(scrape_mcmod.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(scrape_mcmod.main(), 1)
                pages = [call.args[0].rsplit("=", 1)[1] for call in session.get.call_args_list]
                self.assertEqual(pages, ["12", "11"] if checkpoint == "12" else ["12"])
                self.assertEqual(self.progress.read_text(encoding="utf-8"), f"12\n{previous}")
                self.assertEqual(self.output.read_text(encoding="utf-8"), "旧|已有|\n")

    def test_reordered_duplicate_stops_current_run_and_resumes_old_checkpoint(self):
        previous_rows = [("甲", "第一个", "First"), ("乙", "第二个", "Second")]
        reordered = previous_rows[::-1]
        fingerprint = scrape_mcmod.page_fingerprint(previous_rows)
        expected_data = "甲|第一个|First\n乙|第二个|Second\n"

        with patch.object(scrape_mcmod, "fetch_modlist_page", side_effect=[
            (previous_rows, False), (reordered, False),
        ]) as fetch, patch.object(scrape_mcmod.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(scrape_mcmod.main(), 1)
        self.assertEqual([call.args[1] for call in fetch.call_args_list], [1, 2])
        self.assertEqual(scrape_mcmod.read_progress(), (2, fingerprint))
        self.assertEqual(self.output.read_text(encoding="utf-8"), expected_data)

        old_fingerprint = scrape_mcmod.page_fingerprint(previous_rows, legacy=True)
        for saved, fetch_pages in [(old_fingerprint, [2, 1]), (fingerprint, [2])]:
            with self.subTest(checkpoint=saved):
                self.progress.write_text(f"2\n{saved}", encoding="utf-8")
                with patch.object(scrape_mcmod, "fetch_modlist_page", side_effect=[
                    (reordered, False), (previous_rows, False),
                ]) as fetch, contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(scrape_mcmod.main(), 1)
                self.assertEqual([call.args[1] for call in fetch.call_args_list], fetch_pages)
                self.assertEqual(scrape_mcmod.read_progress(), (2, fingerprint))
                self.assertEqual(self.output.read_text(encoding="utf-8"), expected_data)


if __name__ == "__main__":
    unittest.main()
