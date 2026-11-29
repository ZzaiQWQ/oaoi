"""
MC百科 模组名称采集脚本
从列表页采集: 简写|中文名|英文名
HTML结构:
  div.modlist-block > .title > p.name > a (中文名含简写)
                              p.ename > a (英文名)
"""
import hashlib
import json
import requests
from bs4 import BeautifulSoup
import re
import time
import os
import sys
import tempfile
from itertools import count
from output_lock import claim_output_lock

OUTPUT_FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mcmod_data.txt")
PROGRESS_FILE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "mcmod_progress.txt")
BASE_URL = "https://www.mcmod.cn/modlist.html?platform=1&page={}"
PAGE_FINGERPRINT_PREFIX = "v2:"
EMPTY_PAGE_SELECTORS = (
    ".modlist-empty",
    ".modlist-none",
    ".no-result",
    ".no-results",
    ".search-empty",
    ".empty-result",
)
EMPTY_PAGE_TEXTS = (
    "没有找到相关内容",
    "没有找到相关模组",
    "暂无相关模组",
    "没有符合条件的模组",
    "没有更多内容",
)

HEADERS = {
    "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
    "Accept": "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    "Accept-Language": "zh-CN,zh;q=0.9,en;q=0.8",
    "Referer": "https://www.mcmod.cn/",
}

def read_progress():
    if not os.path.exists(PROGRESS_FILE):
        return 1, None
    try:
        with open(PROGRESS_FILE, "r", encoding="utf-8") as f:
            rows = f.read().strip().splitlines()
        if not rows or len(rows) > 2:
            raise ValueError("进度行数不正确")
        page = int(rows[0])
        previous = rows[1] if len(rows) == 2 else None
        if previous is not None and not re.fullmatch(r"(?:v2:)?[0-9a-f]{64}", previous):
            raise ValueError("前一页指纹无效")
    except (OSError, ValueError) as error:
        raise RuntimeError("采集进度文件无法读取或已损坏，已保留现有数据") from error
    if page < 1:
        raise RuntimeError("采集进度超出有效页码范围，已保留现有数据")
    if page > 1 and not os.path.isfile(OUTPUT_FILE):
        raise RuntimeError("恢复进度对应的采集数据缺失，不能跳过此前页面")
    return page, previous


def get_start_page():
    return read_progress()[0]


def page_fingerprint(mods, *, legacy=False):
    # 列表顺序可以改变，仍需识别同一批条目。旧指纹只用于读取历史断点。
    encoded = json.dumps(mods if legacy else sorted(mods), ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    sha256 = hashlib.sha256(encoded).hexdigest()
    return sha256 if legacy else f"{PAGE_FINGERPRINT_PREFIX}{sha256}"

def atomic_write_text(path, content):
    directory = os.path.dirname(path)
    os.makedirs(directory, exist_ok=True)
    fd, temp_path = tempfile.mkstemp(
        prefix=f".{os.path.basename(path)}.",
        suffix=".tmp",
        dir=directory,
    )
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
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

def save_progress(page, previous=None):
    text = str(page) if previous is None else f"{page}\n{previous}"
    atomic_write_text(PROGRESS_FILE, text)

def save_output(lines):
    content = "\n".join(lines)
    if lines:
        content += "\n"
    atomic_write_text(OUTPUT_FILE, content)

class PageValidationError(RuntimeError):
    pass

def parse_modlist_page(html):
    """解析并验证单页模组列表"""
    soup = BeautifulSoup(html, "html.parser")
    results = []
    items = soup.select("div.modlist-block")
    invalid_items = 0

    for item in items:
        try:
            # 中文名(含简写): .title .name a
            cn_link = item.select_one(".title .name a")
            # 英文名: .title .ename a
            en_link = item.select_one(".title .ename a")

            cn_raw = cn_link.get_text(strip=True) if cn_link else ""
            en_text = en_link.get_text(strip=True) if en_link else ""

            # 提取简写和中文名
            abbr = ""
            cn_text = cn_raw
            abbr_match = re.match(r'\[([^\]]+)\]\s*', cn_raw)
            if abbr_match:
                abbr = abbr_match.group(1)
                cn_text = cn_raw[abbr_match.end():].strip()

            # 至少有一个名字就保存
            if cn_text or en_text:
                results.append((abbr, cn_text, en_text))
            else:
                invalid_items += 1
        except Exception:
            invalid_items += 1

    if items:
        if invalid_items:
            raise PageValidationError(
                f"列表中有 {invalid_items}/{len(items)} 项结构异常"
            )
        return results, False

    page_text = soup.get_text(" ", strip=True)
    has_list_shell = soup.select_one(
        'form[action*="modlist"], a[href*="modlist.html"], [class*="modlist"]'
    )
    has_empty_marker = soup.select_one(",".join(EMPTY_PAGE_SELECTORS))
    has_empty_text = any(text in page_text for text in EMPTY_PAGE_TEXTS)
    if has_list_shell and (has_empty_marker or has_empty_text):
        return [], True

    raise PageValidationError("页面缺少预期列表结构，可能返回了验证码或异常页面")

def parse_page(html):
    """兼容原有调用，仅返回模组列表"""
    return parse_modlist_page(html)[0]

def main():
    with claim_output_lock(PROGRESS_FILE):
        return collect_mods()

def fetch_modlist_page(session, page):
    url = BASE_URL.format(page)
    for retry in range(3):
        try:
            response = session.get(url, timeout=15)
            if response.status_code == 429:
                wait = 15 * (retry + 1)
                print(f"\n  [429] 限流，等 {wait}s...")
                time.sleep(wait)
                continue
            response.raise_for_status()
            return parse_modlist_page(response.text)
        except Exception as error:
            if retry == 2:
                print(f"\n  [ERR] 页{page}失败: {error}")
            else:
                time.sleep(5)
    return None


def collect_mods():
    start_page, previous_page = read_progress()

    session = requests.Session()
    session.headers.update(HEADERS)

    output_lines = []
    # 没有进度文件时也保留已有数据，重新从首页采集并按内容去重。
    if os.path.exists(OUTPUT_FILE):
        with open(OUTPUT_FILE, "r", encoding="utf-8") as f:
            output_lines = [line.rstrip("\r\n") for line in f]
    output_line_set = set(output_lines)
    total_mods = len(output_lines)

    print(f"MC百科模组数据采集")
    print(f"起始页: {start_page}, 已有: {total_mods} 条")
    print(f"输出: {OUTPUT_FILE}")
    print("-" * 50)
    save_progress(start_page, previous_page)

    # 依据站点确认的空页结束，恢复时也可以继续采集后来新增的页。
    for page in count(start_page):
        result = fetch_modlist_page(session, page)
        if result is None:
            save_progress(page, previous_page)
            print(f"\n  已保留到第 {page} 页的恢复进度，本次采集停止")
            return 1
        mods, is_empty_page = result

        if is_empty_page:
            print(f"\n\n第 {page} 页为正常空页，采集完成，共 {total_mods} 条")
            if os.path.exists(PROGRESS_FILE):
                os.remove(PROGRESS_FILE)
            return

        fingerprint = page_fingerprint(mods)
        lines = [f"{abbr}|{cn}|{en}" for abbr, cn, en in mods]
        legacy_checkpoint = previous_page is None or not previous_page.startswith(PAGE_FINGERPRINT_PREFIX)
        if page == start_page and page > 1 and legacy_checkpoint and all(
            line in output_line_set for line in lines
        ):
            if previous_page == page_fingerprint(mods, legacy=True):
                previous_page = fingerprint
            else:
                # 旧断点未保存无序指纹。重读前页，区分重复响应与数据已写入但页码未提交的重试。
                preceding = fetch_modlist_page(session, page - 1)
                if not preceding or preceding[1]:
                    print(f"\n  无法核对第 {page} 页是否重复，已保留本页恢复进度")
                    return 1
                previous_page = page_fingerprint(preceding[0])
        if fingerprint == previous_page:
            save_progress(page, previous_page)
            print(f"\n  第 {page} 页重复了上一页，已保留本页恢复进度")
            return 1

        page_lines = []
        page_line_set = set()
        for line in lines:
            if line not in output_line_set and line not in page_line_set:
                page_lines.append(line)
                page_line_set.add(line)

        if page_lines or not os.path.exists(OUTPUT_FILE):
            next_output_lines = output_lines + page_lines
            save_output(next_output_lines)
            output_lines = next_output_lines
            output_line_set.update(page_lines)
        total_mods = len(output_lines)
        previous_page = fingerprint
        save_progress(page + 1, previous_page)

        sys.stdout.write(f"\r第 {page} 页，本页 {len(mods)} 条，累计 {total_mods} 条")
        sys.stdout.flush()

        # 每100页多休息
        if page % 100 == 0:
            print(f"\n  休息10s...")
            time.sleep(10)
        else:
            time.sleep(3)  # 3秒间隔

if __name__ == "__main__":
    sys.exit(main())
