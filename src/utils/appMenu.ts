import type { Component } from 'vue'

export interface AppMenuItem {
  key: string
  label: string
  title?: string
  icon?: Component
  disabled?: boolean
  /** 是否在该项上方显示分隔线（由分组展开时统一计算） */
  divided?: boolean
  danger?: boolean
  action: () => void
}

/** 将若干非空操作组拼成菜单：只在相邻的非空组之间插入分隔线，避免首项或末尾多出分隔线 */
export function buildMenuGroups(groups: AppMenuItem[][]): AppMenuItem[] {
  const result: AppMenuItem[] = []
  let nonEmptyIndex = 0
  for (const group of groups) {
    if (group.length === 0) continue
    group.forEach((item, itemIndex) => {
      result.push({
        ...item,
        divided: Boolean(item.divided || (nonEmptyIndex > 0 && itemIndex === 0))
      })
    })
    nonEmptyIndex += 1
  }
  return result
}
