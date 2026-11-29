"""
Mod 数据采集工具（纯采集，不翻译）
多策略采集: 排序 + 版本 + 加载器 + 分类，实时保存
生成 mod_raw.json: { slug: title, ... }
用法: python scripts/build_cn_db.py
"""

import json, time, os, sys, tempfile, urllib.request, urllib.parse
from output_lock import claim_output_lock

OUTPUT = os.path.join(os.path.dirname(__file__), "..", "src-tauri", "mod_raw.json")
PAGE_SIZE = 100
MAX_OFFSET = 10000

def save(all_mods):
    directory = os.path.dirname(OUTPUT)
    os.makedirs(directory, exist_ok=True)
    fd, temp_path = tempfile.mkstemp(
        prefix=f".{os.path.basename(OUTPUT)}.",
        suffix=".tmp",
        dir=directory,
    )
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(all_mods, f, ensure_ascii=False, indent=2)
            f.flush()
            os.fsync(f.fileno())
        os.replace(temp_path, OUTPUT)
    except Exception:
        try:
            os.unlink(temp_path)
        except FileNotFoundError:
            pass
        raise

def fetch(facets_str, sort_by, offset):
    facets = urllib.parse.quote(facets_str)
    url = f"https://api.modrinth.com/v2/search?facets={facets}&limit={PAGE_SIZE}&offset={offset}&index={sort_by}"
    req = urllib.request.Request(url, headers={"User-Agent": "OaoiLauncher/1.0"})
    with urllib.request.urlopen(req, timeout=15) as resp:
        return json.loads(resp.read().decode("utf-8"))

def crawl(label, facets_str, sort_by, all_mods, failed_pages):
    """采集一个维度，直到返回空页或到达偏移上限。"""
    # 已采到的页面后仍可能有新数据。续跑时按页去重，不能把重复页当作结束。
    print(f"\n--- {label} (排序:{sort_by}) ---")
    offset = 0
    total_new = 0
    total_renamed = 0
    while offset < MAX_OFFSET:
        try:
            data = fetch(facets_str, sort_by, offset)
            hits = data.get("hits") if isinstance(data, dict) else None
            # 只有明确的空列表表示采完，异常页面不能写入半批数据。
            if not isinstance(hits, list) or any(
                not isinstance(hit, dict)
                or any(not isinstance(hit.get(key), str) or not hit[key].strip() for key in ("slug", "title"))
                for hit in hits
            ):
                raise ValueError("Modrinth 搜索响应缺少有效的 hits 列表")
        except Exception as e:
            print(f"  错误 offset={offset}: {e}", file=sys.stderr)
            failed_pages.append(f"{label}/{sort_by}（offset={offset}）")
            break
        if not hits:
            break
        new = 0
        renamed = 0
        for h in hits:
            slug = h["slug"]
            title = h["title"]
            if all_mods.get(slug) == title:
                continue
            if slug in all_mods:
                renamed += 1
            else:
                new += 1
            all_mods[slug] = title
        total_new += new
        total_renamed += renamed
        # 已有项目改名时也保存其最新原标题，供翻译缓存判断。
        if new or renamed:
            save(all_mods)
        print(f"  offset={offset} | +{new} | 改名 {renamed} | 总计 {len(all_mods)}")
        offset += PAGE_SIZE
        time.sleep(0.15)
    print(f"  本轮新增 {total_new} | 改名 {total_renamed} | 总计 {len(all_mods)}")

def collect():
    print("=== Mod 数据采集工具 ===")
    print(f"输出: {OUTPUT}\n")

    all_mods = {}
    failed_pages = []
    if os.path.exists(OUTPUT):
        with open(OUTPUT, "r", encoding="utf-8") as f:
            all_mods = json.load(f)
        print(f"已有 {len(all_mods)} 条, 增量模式\n")

    # ===== 1. 按排序方式采集（最新发布的优先，下载量少的先采） =====
    print("\n========== 阶段 1: 按排序采集 ==========")
    for sort in ["newest", "updated", "follows", "downloads"]:
        crawl("全部mod", '[["project_type:mod"]]', sort, all_mods, failed_pages)

    # ===== 2. 按加载器采集 =====
    print("\n========== 阶段 2: 按加载器采集 ==========")
    for loader in ["forge", "fabric", "neoforge", "quilt"]:
        facets = f'[["project_type:mod"],["categories:{loader}"]]'
        crawl(f"加载器 {loader}", facets, "downloads", all_mods, failed_pages)

    # ===== 3. 按分类采集 =====
    print("\n========== 阶段 3: 按分类采集 ==========")
    categories = [
        "adventure", "cursed", "decoration", "economy", "equipment",
        "food", "game-mechanics", "library", "magic", "management",
        "minigame", "mobs", "optimization", "social", "storage",
        "technology", "transportation", "utility", "worldgen",
    ]
    for cat in categories:
        facets = f'[["project_type:mod"],["categories:{cat}"]]'
        crawl(f"分类 {cat}", facets, "downloads", all_mods, failed_pages)

    # ===== 4. 按版本采集（最全面，放最后）=====
    print("\n========== 阶段 4: 按版本采集 ==========")
    versions = [
        "1.21.5", "1.21.4", "1.21.3", "1.21.2", "1.21.1", "1.21",
        "1.20.6", "1.20.4", "1.20.2", "1.20.1", "1.20",
        "1.19.4", "1.19.3", "1.19.2", "1.19.1", "1.19",
        "1.18.2", "1.18.1", "1.18",
        "1.17.1", "1.17",
        "1.16.5", "1.16.4", "1.16.3", "1.16.2", "1.16.1",
        "1.15.2", "1.15.1",
        "1.14.4", "1.14.3", "1.14.2",
        "1.13.2",
        "1.12.2", "1.12.1", "1.12",
        "1.11.2", "1.10.2",
        "1.9.4", "1.8.9", "1.7.10",
    ]
    for ver in versions:
        facets = f'[["project_type:mod"],["versions:{ver}"]]'
        crawl(f"版本 {ver}", facets, "downloads", all_mods, failed_pages)

    save(all_mods)
    if failed_pages:
        # 已成功采集的页仍保留，调用方可通过退出状态识别本次结果不完整。
        print(f"\n采集未完成，已保存 {len(all_mods)} 个 mod 到 {OUTPUT}", file=sys.stderr)
        print("失败页：" + "、".join(failed_pages), file=sys.stderr)
        return 1
    print(f"\n=== 采集完成! 共 {len(all_mods)} 个 mod ===")
    print(f"文件: {OUTPUT}")
    return 0


def main():
    with claim_output_lock(OUTPUT):
        return collect()


if __name__ == "__main__":
    sys.exit(main())
