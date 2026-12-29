export interface ContextMenuPosition {
  x: number
  y: number
}

/**
 * 计算右键菜单坐标：默认向右下展开，空间不足时翻到光标左/上方，再收敛进视口边距内。
 * 菜单自身通过 CSS 限制最大宽高，因此超小窗口下也不会超出屏幕。
 */
export function computeContextMenuPosition(
  anchorX: number,
  anchorY: number,
  menuWidth: number,
  menuHeight: number,
  viewportWidth: number,
  viewportHeight: number,
  margin = 8
): ContextMenuPosition {
  const fitsRight = anchorX + menuWidth + margin <= viewportWidth
  const fitsBelow = anchorY + menuHeight + margin <= viewportHeight
  const preferredX = fitsRight ? anchorX : anchorX - menuWidth
  const preferredY = fitsBelow ? anchorY : anchorY - menuHeight

  const maxX = Math.max(margin, viewportWidth - menuWidth - margin)
  const maxY = Math.max(margin, viewportHeight - menuHeight - margin)

  return {
    x: Math.min(Math.max(margin, preferredX), maxX),
    y: Math.min(Math.max(margin, preferredY), maxY)
  }
}
