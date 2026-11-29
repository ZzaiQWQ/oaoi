import json, urllib.request, urllib.parse, time, os, tempfile
from output_lock import claim_output_lock

BASE_DIR = os.path.abspath(os.path.join(os.path.dirname(__file__), '..'))

def load_dict():
    d = {}
    dict_path = os.path.join(BASE_DIR, 'scripts', 'mcmod_dict.txt')
    if os.path.exists(dict_path):
        with open(dict_path, 'r', encoding='utf-8-sig') as f:
            for line in f:
                if '=' in line:
                    k, v = line.strip().split('=', 1)
                    d[k.strip().lower()] = v.strip()
    return d

MC_DICT = load_dict()

def atomic_write_utf8(path, content):
    directory = os.path.dirname(path)
    os.makedirs(directory, exist_ok=True)
    fd, temp_path = tempfile.mkstemp(
        prefix=f".{os.path.basename(path)}.",
        suffix=".tmp",
        dir=directory,
    )
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as f:
            f.write(content)
            f.flush()
            os.fsync(f.fileno())
        os.replace(temp_path, path)
    except Exception:
        try:
            os.unlink(temp_path)
        except FileNotFoundError:
            pass
        raise

GENERATED_HEADER = "# 以下条目由 scripts/auto_translate.py 生成"
MANUAL_OVERRIDE_HEADER = "# 以下为 scripts/auto_translate.py 生成的人工更正"
MANUAL_OVERRIDE_FOOTER = "# 人工更正结束"

def normalized_title(title):
    return " ".join(title.split())

def cached_translation(record, title):
    if not isinstance(record, dict) or record.get("source_title") != normalized_title(title):
        return None
    text = record.get("translation")
    return text if isinstance(text, str) else None

def migrate_legacy_translations(path, titles, translations):
    legacy_slugs = [
        slug for slug, translation in translations.items()
        if isinstance(translation, str) and isinstance(titles.get(slug), str)
    ]
    if not legacy_slugs:
        return False
    previous_titles = {}
    with open(path, "r", encoding="utf-8-sig") as f:
        generated = False
        for line in f:
            line = line.rstrip("\r\n")
            if line == GENERATED_HEADER:
                generated = True
            elif generated:
                columns = line.split("|", 2)
                if len(columns) == 3:
                    slug, translated, title = columns
                    previous_titles[slug] = (translated, title)
    for slug in legacy_slugs:
        text = translations[slug]
        exported_text, exported_title = previous_titles.get(slug, (None, ""))
        # 只有旧词库能证明译文对应的原标题，缺少证据时交给本轮重新翻译。
        source_title = None
        if exported_text == normalized_title(text.replace("|", " ")):
            source_title = normalized_title(exported_title) or None
        translations[slug] = {
            "source_title": source_title,
            "translation": text,
        }
    return True

def export_launcher_dictionary(path, titles, translations):
    with open(path, "r", encoding="utf-8", newline="") as f:
        existing = f.read()
    bom = "\ufeff" if existing.startswith("\ufeff") else ""
    lines = existing.removeprefix(bom).splitlines(keepends=True)
    if lines and lines[0].rstrip("\r\n") == MANUAL_OVERRIDE_HEADER:
        end = next(
            (index for index, line in enumerate(lines) if line.rstrip("\r\n") == MANUAL_OVERRIDE_FOOTER),
            None,
        )
        if end is None:
            raise RuntimeError("词库的人工更正区不完整，已保留原文件")
        lines = lines[end + 1:]
    # 原有词库仍完整保留，只有明确的人工更正排在它前面，优先命中运行时索引。
    base = []
    for line in lines:
        if line.rstrip("\r\n") == GENERATED_HEADER:
            break
        base.append(line)
    rows = []
    overrides = []
    for slug, record in sorted(translations.items()):
        title = titles.get(slug)
        if not isinstance(title, str):
            continue
        translation = cached_translation(record, title)
        if translation is None:
            continue
        if not slug or any(c.isspace() or c == "|" for c in slug):
            continue
        original = normalized_title(title)
        translated = " ".join(translation.replace("|", " ").split())
        if original and translated and original != translated:
            target = overrides if record.get("manual_override") is True else rows
            target.append(f"{slug}|{translated}|{original}")
    updated = "".join(base)
    newline = "\r\n" if "\r\n" in existing else "\n"
    if rows:
        if updated and not updated.endswith("\n"):
            updated += newline
        updated += newline.join([GENERATED_HEADER, *rows, ""])
    if overrides:
        updated = newline.join([MANUAL_OVERRIDE_HEADER, *overrides, MANUAL_OVERRIDE_FOOTER, ""]) + updated
    updated = bom + updated
    if updated != existing:
        atomic_write_utf8(path, updated)

def exact_match(slug, title):
    slug_lower = slug.lower().strip()
    if slug_lower in MC_DICT:
        return MC_DICT[slug_lower]
    return None

def refresh_manual_translations(titles, translations):
    changed = False
    for slug, title in titles.items():
        manual_text = exact_match(slug, title)
        cached = translations.get(slug)
        if manual_text is None:
            if isinstance(cached, dict) and cached.get("manual_override") is True:
                # 移除人工词条后，仅让这个项目重新进入翻译队列。
                del translations[slug]
                changed = True
            continue
        record = {
            "source_title": normalized_title(title),
            "translation": manual_text,
            "manual_override": True,
        }
        if cached != record:
            translations[slug] = record
            changed = True
    return changed

def apply_post_translation_fixes(original_title, translated):
    # Convert obvious machine translation errors using common terms
    orig_lower = original_title.lower()
    
    if orig_lower.startswith('create ') or orig_lower.startswith('create:') or orig_lower.startswith('create -'):
        translated = translated.replace('创建', '机械动力').replace('创造', '机械动力')
        
    if 'tinkers' in orig_lower or "tinker's" in orig_lower:
        translated = translated.replace('修补匠', '匠魂').replace('工匠', '匠魂')
        
    if 'delight' in orig_lower:
        translated = translated.replace('喜悦', '乐事').replace('的喜悦', '乐事')
        
    if 'macaw' in orig_lower:
        translated = translated.replace('金刚鹦鹉', '金刚鹦鹉')
        
    if 'yung' in orig_lower:
        translated = translated.replace('荣格', 'YUNG')
        
    if 'cobblemon' in orig_lower:
        translated = translated.replace('鹅卵石怪物', '宝可梦').replace('鹅卵石兽', '宝可梦').replace('鹅卵石', '宝可梦')
        
    if 'compat' in orig_lower:
        translated = translated.replace('紧凑', '兼容').replace('的兼容', '兼容')

    if 'reforged' in orig_lower:
        translated = translated.replace('重铸', '重置版').replace('的重铸', '重置版')
        
    return translated

def request_translation(text):
    url = f"https://translate.googleapis.com/translate_a/single?client=gtx&sl=en&tl=zh-CN&dt=t&q={urllib.parse.quote(text)}"
    req = urllib.request.Request(url, headers={
        'User-Agent': 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36'
    })

    for attempt in range(5):
        try:
            with urllib.request.urlopen(req, timeout=15) as resp:
                data = json.loads(resp.read().decode('utf-8'))
            return ''.join(i[0] for i in data[0] if i[0])
        except Exception as e:
            print(f"    [警告] 翻译接口异常 ({e})，正在重试 {attempt+1}/5...")
            time.sleep(10)

    raise RuntimeError("多次重试失败，已停止脚本防污染数据！")

def translate_batch(slugs, titles):
    results = [exact_match(slugs[i], titles[i]) for i in range(len(slugs))]
    for i, title in enumerate(titles):
        if results[i] is None and not title.strip():
            results[i] = title

    need_translation_indices = [i for i, result in enumerate(results) if result is None]
    if not need_translation_indices:
        return results

    texts_to_translate = [titles[i] for i in need_translation_indices]
    combined_result = request_translation('\n'.join(texts_to_translate))
    api_res = [text.strip() for text in combined_result.split('\n')]

    # 批量接口吞掉空行时逐条回退，避免翻译写入错误条目。
    if len(api_res) != len(texts_to_translate) or any(not text for text in api_res):
        print("    [警告] 批量翻译结果数量异常，改为逐条翻译...")
        api_res = []
        for text in texts_to_translate:
            translated = request_translation(text).strip()
            if not translated:
                raise RuntimeError("翻译接口返回空结果，已保留现有进度")
            api_res.append(translated)

    for idx, orig_index in enumerate(need_translation_indices):
        translated_text = api_res[idx]
        fixed_text = apply_post_translation_fixes(titles[orig_index], translated_text)
        results[orig_index] = fixed_text

    return results

raw_file = os.path.join(BASE_DIR, 'src-tauri', 'mod_raw.json')
cn_file = os.path.join(BASE_DIR, 'src-tauri', 'mod_cn.json')
launcher_dictionary = os.path.join(BASE_DIR, 'src-tauri', 'modcn.txt')

def auto_run():
    # 翻译缓存和导出的词库由同一轮任务依次提交，避免旧快照覆盖另一个进程。
    with claim_output_lock(cn_file):
        translate_and_export()

def translate_and_export():
    print("====== 自动化汉化进程 (带本地精准词典版) 已启动 ======")
    print(f"已加载 {len(MC_DICT)} 条人工精修词汇！")
    
    export_existing = True
    while True:
        with open(raw_file, 'r', encoding='utf-8') as f: raw = json.load(f)
        try:
            with open(cn_file, 'r', encoding='utf-8') as f: cn = json.load(f)
        except FileNotFoundError:
            cn = {}
        migrated = migrate_legacy_translations(launcher_dictionary, raw, cn)
        manual_updated = refresh_manual_translations(raw, cn)
        if migrated or manual_updated:
            atomic_write_utf8(cn_file, json.dumps(cn, ensure_ascii=False, indent=2))
        if export_existing or migrated or manual_updated:
            export_launcher_dictionary(launcher_dictionary, raw, cn)
            export_existing = False

        missing = [slug for slug, title in raw.items() if cached_translation(cn.get(slug), title) is None]
        if not missing:
            print(f"\n当前 {len(raw)} 个模组的标题已处理完成")
            break
            
        print(f"\n[实时进度] 目前完成: {len(raw) - len(missing)}/{len(raw)}。剩余待跑: {len(missing)}")
        
        batch_keys = missing[:50]
        batch_titles = [raw[k] for k in batch_keys]
        
        print(f"  -> 正在飞速翻译下 50 条 (例如首个: {batch_titles[0]})...")
        translated = translate_batch(batch_keys, batch_titles)
        
        if len(translated) < len(batch_titles):
            translated.extend(batch_titles[len(translated):])
        elif len(translated) > len(batch_titles):
            translated = translated[:len(batch_titles)]
            
        for slug, title, translation in zip(batch_keys, batch_titles, translated):
            cn[slug] = {
                "source_title": normalized_title(title),
                "translation": translation,
            }
            
        atomic_write_utf8(cn_file, json.dumps(cn, ensure_ascii=False, indent=2))
        export_launcher_dictionary(launcher_dictionary, raw, cn)
            
        print(f"  -> 本批次写入成功！安全休眠 6 秒避免封禁 IP...")
        time.sleep(6)

if __name__ == '__main__':
    auto_run()
