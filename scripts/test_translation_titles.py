import contextlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import urllib.parse

import auto_translate
import build_cn_db


class TranslationTitleTests(unittest.TestCase):
    def test_collector_updates_title_without_changing_slug(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            raw_path = root / "src-tauri" / "mod_raw.json"
            raw_path.parent.mkdir()
            raw_path.write_text('{"renamed":"Old Title"}', encoding="utf-8")
            def response(request, timeout):
                query = urllib.parse.parse_qs(urllib.parse.urlsplit(request.full_url).query)
                hits = [{"slug": "renamed", "title": "New Title"}] if query["offset"] == ["0"] else []
                return io.BytesIO(json.dumps({"hits": hits}).encode("utf-8"))

            with patch.object(build_cn_db, "OUTPUT", raw_path), patch("urllib.request.urlopen", side_effect=response), patch("time.sleep"):
                with contextlib.redirect_stdout(io.StringIO()):
                    self.assertEqual(build_cn_db.main(), 0)
            self.assertEqual(json.loads(raw_path.read_text(encoding="utf-8")), {"renamed": "New Title"})

    def test_bad_collector_page_reports_failure_without_overwriting_existing_titles(self):
        with tempfile.TemporaryDirectory() as directory:
            raw_path = Path(directory) / "raw.json"
            original = {"kept": "Kept Title"}
            raw_path.write_text(json.dumps(original), encoding="utf-8")
            bad_page = {"hits": [{"slug": "new", "title": "New Title"}, {"slug": "invalid"}]}
            for reply in ({"error": "unavailable"}, bad_page):
                output = io.StringIO()
                with patch.object(build_cn_db, "OUTPUT", raw_path), patch.object(
                    build_cn_db, "fetch", return_value=reply
                ), contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(output):
                    self.assertEqual(build_cn_db.main(), 1)
                self.assertIn("失败页", output.getvalue())
                self.assertEqual(json.loads(raw_path.read_text(encoding="utf-8")), original)

    def test_running_writers_block_duplicate_collection_and_translation(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            raw, cn = root / "raw.json", root / "cn.json"
            with patch.object(build_cn_db, "OUTPUT", raw), build_cn_db.claim_output_lock(raw):
                with self.assertRaisesRegex(RuntimeError, "输出锁"):
                    build_cn_db.main()
            with patch.object(auto_translate, "cn_file", cn), auto_translate.claim_output_lock(cn):
                with self.assertRaisesRegex(RuntimeError, "输出锁"):
                    auto_translate.auto_run()
            self.assertFalse(raw.exists())
            self.assertFalse(cn.exists())

    def test_manual_dictionary_reads_first_entry_with_utf8_bom(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            folder = root / "scripts"
            folder.mkdir()
            (folder / "mcmod_dict.txt").write_text("first=首个修正\nsecond=后续修正\n", encoding="utf-8-sig")
            with patch.object(auto_translate, "BASE_DIR", root):
                self.assertEqual(auto_translate.load_dict(), {"first": "首个修正", "second": "后续修正"})

    def test_legacy_cache_retranslates_only_the_renamed_title(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            raw_path = root / "raw.json"
            cache_path = root / "cn.json"
            dictionary = root / "dictionary.txt"
            raw_path.write_text('{"renamed":"New Title","kept":"Kept Title"}', encoding="utf-8")
            cache_path.write_text('{"renamed":"旧译名","kept":"保留译名"}', encoding="utf-8")
            manual = "manual|手工词条|Manual Title"
            dictionary.write_text(
                f"{manual}\n{auto_translate.GENERATED_HEADER}\n"
                "renamed|旧译名|Old Title\nkept|保留译名|Kept Title\n",
                encoding="utf-8",
            )
            with patch.multiple(
                auto_translate, raw_file=raw_path, cn_file=cache_path, launcher_dictionary=dictionary
            ), patch.object(auto_translate, "translate_batch", return_value=["新译名"]) as translate:
                with patch.object(auto_translate.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
                    auto_translate.auto_run()
            translate.assert_called_once_with(["renamed"], ["New Title"])
            self.assertIn(manual, dictionary.read_text(encoding="utf-8"))
            cache = json.loads(cache_path.read_text(encoding="utf-8"))
            self.assertEqual(cache["renamed"], {"source_title": "New Title", "translation": "新译名"})
            self.assertEqual(cache["kept"], {"source_title": "Kept Title", "translation": "保留译名"})

    def test_legacy_cache_without_matching_export_retranslates_current_titles(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            raw_path = root / "raw.json"
            cache_path = root / "cn.json"
            dictionary = root / "dictionary.txt"
            raw_path.write_text('{"missing":"New Title","mismatch":"Changed Title"}', encoding="utf-8")
            cache_path.write_text('{"missing":"旧缓存","mismatch":"另一份缓存"}', encoding="utf-8")
            dictionary.write_text(
                f"{auto_translate.GENERATED_HEADER}\nmismatch|较早译名|Old Title\n",
                encoding="utf-8-sig",
            )
            with patch.multiple(
                auto_translate, raw_file=raw_path, cn_file=cache_path, launcher_dictionary=dictionary
            ), patch.object(auto_translate, "translate_batch", return_value=["新译名", "更新译名"]) as translate:
                with patch.object(auto_translate.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
                    auto_translate.auto_run()
            translate.assert_called_once_with(["missing", "mismatch"], ["New Title", "Changed Title"])
            cache = json.loads(cache_path.read_text(encoding="utf-8"))
            self.assertEqual(cache["missing"], {"source_title": "New Title", "translation": "新译名"})
            self.assertEqual(cache["mismatch"], {"source_title": "Changed Title", "translation": "更新译名"})

    def test_manual_override_updates_existing_cache_and_can_be_removed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            raw_path = root / "raw.json"
            cache_path = root / "cn.json"
            dictionary = root / "dictionary.txt"
            raw_path.write_text('{"known":"Existing Title"}', encoding="utf-8")
            cache_path.write_text(
                '{"known":{"source_title":"Existing Title","translation":"旧译名"}}',
                encoding="utf-8",
            )
            dictionary.write_text(
                "known|原词库旧译名|Existing Title\nmanual|手工词条|Manual Title\n", encoding="utf-8"
            )

            with patch.multiple(
                auto_translate, raw_file=raw_path, cn_file=cache_path, launcher_dictionary=dictionary
            ), patch.object(auto_translate, "translate_batch", return_value=["自动译名"]) as translate:
                with patch.object(auto_translate.time, "sleep"), contextlib.redirect_stdout(io.StringIO()):
                    for manual in ("新人工译名", "更正译名"):
                        with patch.dict(auto_translate.MC_DICT, {"known": manual}, clear=True):
                            auto_translate.auto_run()
                        exported = dictionary.read_text(encoding="utf-8")
                        self.assertLess(
                            exported.index(f"known|{manual}|Existing Title"),
                            exported.index("known|原词库旧译名|Existing Title"),
                        )
                    translate.assert_not_called()
                    with patch.dict(auto_translate.MC_DICT, clear=True):
                        auto_translate.auto_run()
                translate.assert_called_once_with(["known"], ["Existing Title"])
            exported = dictionary.read_text(encoding="utf-8")
            self.assertNotIn(auto_translate.MANUAL_OVERRIDE_HEADER, exported)
            self.assertIn("known|自动译名|Existing Title", exported)
            self.assertIn("manual|手工词条|Manual Title", exported)


if __name__ == "__main__":
    unittest.main()
