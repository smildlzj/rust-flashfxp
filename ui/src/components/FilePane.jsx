import { t, formatNumber } from '../i18n.js'
import React, { useRef, useState } from 'react'
import { highlightColor } from '../highlights.js'
import { Ico } from '../winicons.jsx'
import { humanSize, fmtTime } from '../api.js'

// 固定列默认宽度按最长的实际格式预留：大小 "1023.99 MB"、时间含秒 19 个字符、属性 10 位权限
const DEFAULT_COL_WIDTHS = { size: 100, time: 156, attrs: 96 }
const colStorageKey = (pane) => `fx.colwidths.${pane}`
const loadColWidths = (pane) => {
  try { return { ...DEFAULT_COL_WIDTHS, ...JSON.parse(localStorage.getItem(colStorageKey(pane)) || '{}') } }
  catch { return { ...DEFAULT_COL_WIDTHS } }
}

export function fileIcon(entry) {
  if (entry.isDir) return 'folder'
  const ext = entry.name.split('.').pop().toLowerCase()
  if (['zip', 'gz', 'bz2', 'xz', 'tar', '7z', 'rar', 'tgz'].includes(ext)) return 'archive'
  if (['png', 'jpg', 'jpeg', 'gif', 'webp', 'svg', 'ico', 'heic'].includes(ext)) return 'image'
  if (['mp3', 'wav', 'flac', 'aac', 'ogg', 'm4a'].includes(ext)) return 'audio'
  if (['mp4', 'mov', 'avi', 'mkv', 'webm'].includes(ext)) return 'video'
  if (['js', 'jsx', 'ts', 'tsx', 'rs', 'py', 'html', 'css', 'json', 'toml', 'xml', 'sh', 'yml', 'yaml'].includes(ext)) return 'code'
  if (['txt', 'md', 'log', 'csv', 'pdf', 'doc', 'docx', 'rtf'].includes(ext)) return 'text'
  return 'file'
}

const MARK_TXT = { same: '·', only: '＋', diff: '▲' }

export default function FilePane({
  pane, title, entries, selectedNames, marks, address, connected, diskFree, host, sort,
  onNavigate, onRefresh, onFocus, onSelect, onActivate, onAction, onAddressGo, onHome,
  onContextMenu, onDropTransfer, highlightRules = [],
}) {
  const pointerDrag = useRef(null)
  const suppressClick = useRef(false)
  const [colWidths, setColWidths] = useState(() => loadColWidths(pane))
  const colResize = useRef(null)
  const suppressSort = useRef(false)
  const files = entries.filter(e => !e.isDir).length
  const dirs = entries.filter(e => e.isDir).length
  const total = entries.reduce((s, e) => s + (e.size || 0), 0)
  const isLocal = pane === 'local'

  const rowMenu = (e, i) => {
    const target = entries[i]
    e.currentTarget?.closest('[data-file-list]')?.focus({ preventScroll: true })
    const hasFile = selectedNames.has(target.name)
      ? entries.some(entry => !entry.isDir && selectedNames.has(entry.name))
      : !target.isDir
    const fileActionDisabled = !hasFile || (!isLocal && !connected)
    onSelect(i, { context: true })
    onContextMenu && onContextMenu(e, [
      { label: isLocal ? t("transfer_upload_to_remote") : t("transfer_download_to_local"), key: 'Ctrl+T', disabled: !connected, act: () => onAction('transfer', target) },
      { sep: true },
      { label: t("view_file"), key: 'Ctrl+V', disabled: fileActionDisabled, act: () => onAction('view', target) },
      { label: t("edit_file"), key: 'Ctrl+E', disabled: fileActionDisabled, act: () => onAction('edit', target) },
      { sep: true },
      { label: t("rename_2"), key: 'F2', act: () => onAction('rename', target) },
      { label: t("delete"), key: 'Del', act: () => onAction('delete', target) },
      { sep: true },
      { label: t("new_folder"), key: 'Insert', act: () => onAction('mkdir') },
      { label: t("refresh"), key: 'F5', act: onRefresh },
      { sep: true },
      { label: t("compare_with_other_pane"), disabled: !connected, act: () => onAction('compare') },
      { label: t("clear_comparison_marks"), act: () => onAction('clear-compare') },
      { sep: true },
      { label: t("copy_path"), act: () => navigator.clipboard?.writeText(`${address || ''}/${entries[i]?.name || ''}`) },
    ], i)
  }

  const bgMenu = (e) => {
    onContextMenu && onContextMenu(e, [
      { label: t("refresh"), key: 'F5', act: onRefresh },
      { label: t("parent_directory"), act: onNavigate },
      { label: isLocal ? t("home_directory") : t("root_directory"), act: onHome },
      { sep: true },
      { label: t("new_folder"), key: 'Insert', act: () => onAction('mkdir') },
      { label: t("compare_with_other_pane"), disabled: !connected, act: () => onAction('compare') },
      { label: t("clear_comparison_marks"), act: () => onAction('clear-compare') },
      { sep: true },
      { label: t("sort_by_name"), act: () => onAction('sort-name') },
      { label: t("sort_by_size"), act: () => onAction('sort-size') },
      { label: t("sort_by_time"), act: () => onAction('sort-time') },
    ])
  }

  // 列宽拖拽：手柄捕获指针，拖动中实时改宽；松开时持久化；双击恢复默认
  const startColResize = (key) => (ev) => {
    ev.preventDefault()
    ev.stopPropagation()
    const th = ev.currentTarget.closest('th')
    colResize.current = { key, x: ev.clientX, width: th.getBoundingClientRect().width, moved: false }
    ev.currentTarget.setPointerCapture(ev.pointerId)
  }
  const onColResizeMove = (ev) => {
    const drag = colResize.current
    if (!drag) return
    const dx = ev.clientX - drag.x
    if (Math.abs(dx) > 2) drag.moved = true
    setColWidths(prev => ({ ...prev, [drag.key]: Math.max(40, Math.round(drag.width + dx)) }))
  }
  const onColResizeUp = (ev) => {
    const drag = colResize.current
    if (!drag) return
    if (drag.moved) suppressSort.current = true
    colResize.current = null
    ev.currentTarget.releasePointerCapture?.(ev.pointerId)
    setColWidths(prev => {
      try { localStorage.setItem(colStorageKey(pane), JSON.stringify(prev)) } catch {}
      return prev
    })
  }
  const resetColWidth = (key) => (ev) => {
    ev.preventDefault()
    ev.stopPropagation()
    setColWidths(prev => {
      const next = { ...prev, [key]: DEFAULT_COL_WIDTHS[key] }
      try { localStorage.setItem(colStorageKey(pane), JSON.stringify(next)) } catch {}
      return next
    })
  }
  const resizer = (key) => (
    <span className="fx-col-resizer" onPointerDown={startColResize(key)} onPointerMove={onColResizeMove}
      onPointerUp={onColResizeUp} onDoubleClick={resetColWidth(key)} />
  )

  const th = (key, label, cls = '') => (
    <th className={`${cls} ${sort?.key === key ? 'fx-sorted' : ''} ${sort?.key === key && sort?.desc ? 'desc' : ''}`}
        onClick={() => {
          if (suppressSort.current) { suppressSort.current = false; return }
          onAction(`sort-${key}`)
        }}>{label}{key !== 'name' && resizer(key)}</th>
  )

  return (
    <div
      className="fx-pane" data-transfer-pane={pane}
      onKeyDown={ev => {
        if (ev.key !== 'Escape') return
        pointerDrag.current = null
        document.querySelectorAll('[data-transfer-pane]').forEach(el => el.classList.remove('fx-drop-target'))
      }}
    >
      {/* 文件列表（ListView 报表） */}
      <div className="fx-list-wrap fx-scroll" data-file-list={pane} tabIndex={0}
        aria-label={title} onFocus={onFocus} onContextMenu={bgMenu}>
        <table className="fx-list listview">
          <colgroup>
            <col />
            <col style={{ width: colWidths.size }} />
            <col style={{ width: colWidths.time }} />
            {!isLocal && <col style={{ width: colWidths.attrs }} />}
          </colgroup>
          <thead>
            <tr>
              {th('name', t("name"))}
              {th('size', t("size"), 'fx-th-right')}
              {th('time', t("modified"))}
              {!isLocal && <th className="fx-th-attrs">{t("attributes")}{resizer('attrs')}</th>}
            </tr>
          </thead>
          <tbody>
            {/* 原版固定首行：上级目录 */}
            <tr className="fx-row-up" onDoubleClick={onNavigate} onClick={() => onSelect(null)}>
              <td>
                <div className="fx-cell">
                  <span className="fx-cell-icon"><Ico name="up" size={16} /></span>
                  <span className="fx-cell-name">{t("parent_directory")}</span>
                </div>
              </td>
              <td /><td />{!isLocal && <td />}
            </tr>
            {entries.map((e, i) => (
              <tr
                key={e.name}
                data-file-row
                draggable={false}
                className={`${selectedNames.has(e.name) ? 'fx-selected' : ''} ${marks && marks[e.name] ? `fx-mark-${marks[e.name]}` : ''}`}
                onPointerDown={ev => {
                  if (ev.button !== 0) return
                  suppressClick.current = false
                  ev.currentTarget.closest?.('[data-file-list]')?.focus({ preventScroll: true })
                  pointerDrag.current = {
                    x: ev.clientX, y: ev.clientY,
                    entries: (selectedNames.has(e.name) ? entries.filter(item => selectedNames.has(item.name)) : [e])
                      .map(item => ({ ...item, path: `${(address || '').replace(/\/$/, '')}/${item.name}` })),
                  }
                  ev.currentTarget.setPointerCapture(ev.pointerId)
                }}
                onPointerMove={ev => {
                  const drag = pointerDrag.current
                  if (!drag || Math.hypot(ev.clientX - drag.x, ev.clientY - drag.y) < 5) return
                  drag.moved = true
                  ev.preventDefault()
                  const target = document.elementFromPoint(ev.clientX, ev.clientY)?.closest('[data-transfer-pane]')
                  document.querySelectorAll('[data-transfer-pane]').forEach(el => {
                    el.classList.toggle('fx-drop-target', connected && el === target && el.dataset.transferPane !== pane)
                  })
                }}
                onPointerUp={ev => {
                  const drag = pointerDrag.current
                  pointerDrag.current = null
                  if (!drag?.moved) return
                  suppressClick.current = true
                  const target = document.elementFromPoint(ev.clientX, ev.clientY)?.closest('[data-transfer-pane]')
                  document.querySelectorAll('[data-transfer-pane]').forEach(el => el.classList.remove('fx-drop-target'))
                  if (!connected || !target || target.dataset.transferPane === pane) return
                  const direction = pane === 'local' ? 'upload' : 'download'
                  for (const entry of drag.entries) onDropTransfer?.(direction, entry.name, entry.isDir, entry.path)
                }}
                onLostPointerCapture={() => {
                  pointerDrag.current = null
                  document.querySelectorAll('[data-transfer-pane]').forEach(el => el.classList.remove('fx-drop-target'))
                }}
                onClick={ev => {
                  if (suppressClick.current) { suppressClick.current = false; return }
                  ev.currentTarget.closest('[data-file-list]')?.focus({ preventScroll: true })
                  onSelect(i, ev)
                }}
                onDoubleClick={ev => { if (!ev.shiftKey && !ev.metaKey && !ev.ctrlKey) onActivate(i) }}
                onContextMenu={(ev) => rowMenu(ev, i)}
              >
                <td title={e.name}>
                  <div className="fx-cell">
                    <span className="fx-cell-icon">
                      <Ico name={fileIcon(e)} size={16} className={e.isDir ? 'fx-folder-icon' : 'fx-file-icon'} />
                    </span>
                    <span className="fx-cell-name" style={{ color: selectedNames.has(e.name) ? undefined : highlightColor(e.name, highlightRules) }}>{e.name}</span>
                    {marks && marks[e.name] && <span className="fx-mark">{MARK_TXT[marks[e.name]]}</span>}
                  </div>
                </td>
                <td className="fx-num">{e.isDir ? '' : humanSize(e.size)}</td>
                <td>{fmtTime(e.mtime)}</td>
                {!isLocal && <td className="fx-perm">{e.perms ? (e.isDir ? 'd' : '-') + e.perms : ''}</td>}
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {/* 栏底统计条（两行） */}
      <div className={`fx-stat ${isLocal ? 'local' : 'remote'}`}>
        <div className="fx-stat-line">
          {formatNumber(files)} {t("files")} {formatNumber(dirs)} {t("folders_total")} {formatNumber(files + dirs)} {t("items")}{total ? humanSize(total) : t("0_bytes")}
          {isLocal && diskFree ? t("value_free", [humanSize(diskFree)]) : ''})
        </div>
        <div className="fx-stat-sub">{isLocal ? t("local_browser") : (host || '')}</div>
      </div>
    </div>
  )
}
