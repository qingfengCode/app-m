<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref, watch } from 'vue'
import { useZIndex } from 'element-plus'
import type { AppMenuItem } from '../utils/appMenu'
import { computeContextMenuPosition } from '../utils/contextMenu'

const props = withDefaults(defineProps<{
  items: AppMenuItem[]
  ariaLabel?: string
}>(), {
  ariaLabel: '应用操作菜单'
})

const visible = defineModel<boolean>('visible', { default: false })

const menuRef = ref<HTMLDivElement | null>(null)
const posX = ref(0)
const posY = ref(0)
const positioned = ref(false)
const zIndex = ref(2000)
const keyboardNav = ref(false)

let anchorX = 0
let anchorY = 0
let needsFocus = false
let listening = false
let openSequence = 0
let previousFocus: HTMLElement | null = null

const CONTEXT_MENU_OPEN_EVENT = 'app-context-menu:open'
const menuToken = Symbol('app-context-menu')

const { nextZIndex } = useZIndex()

function isInsideMenu(target: EventTarget | null) {
  return target instanceof Node && !!menuRef.value?.contains(target)
}

function addGlobalListeners() {
  if (listening) return
  listening = true
  window.addEventListener('pointerdown', handleWindowPointerDown, true)
  window.addEventListener('contextmenu', handleWindowContextMenu, true)
  window.addEventListener('keydown', handleWindowKeydown, true)
  window.addEventListener('scroll', handleWindowScroll, true)
  window.addEventListener('resize', handleWindowDismiss, true)
  // blur 不冒泡：只在 window 本身失焦时触发，避免菜单内按钮切换焦点误关菜单
  window.addEventListener('blur', handleWindowDismiss)
  window.addEventListener('dragstart', handleWindowDismiss, true)
  window.addEventListener(CONTEXT_MENU_OPEN_EVENT, handleOtherMenuOpen)
}

function removeGlobalListeners() {
  if (!listening) return
  listening = false
  window.removeEventListener('pointerdown', handleWindowPointerDown, true)
  window.removeEventListener('contextmenu', handleWindowContextMenu, true)
  window.removeEventListener('keydown', handleWindowKeydown, true)
  window.removeEventListener('scroll', handleWindowScroll, true)
  window.removeEventListener('resize', handleWindowDismiss, true)
  window.removeEventListener('blur', handleWindowDismiss)
  window.removeEventListener('dragstart', handleWindowDismiss, true)
  window.removeEventListener(CONTEXT_MENU_OPEN_EVENT, handleOtherMenuOpen)
}

function handleWindowPointerDown(event: PointerEvent) {
  if (visible.value && !isInsideMenu(event.target)) close(false)
}

function handleWindowContextMenu(event: MouseEvent) {
  if (!visible.value) return
  event.preventDefault()
  if (!isInsideMenu(event.target)) close(false)
}

function handleWindowKeydown(event: KeyboardEvent) {
  if (!visible.value) return
  if (event.key === 'Escape') {
    event.preventDefault()
    event.stopPropagation()
    close(true)
  } else if (event.key === 'Tab') {
    close(false)
  }
}

function handleWindowScroll(event: Event) {
  if (visible.value && !isInsideMenu(event.target)) close(false)
}

function handleWindowDismiss() {
  close(false)
}

function handleOtherMenuOpen(event: Event) {
  if ((event as CustomEvent).detail !== menuToken) {
    close(false)
    previousFocus = null
  }
}

function openDropdownTriggers(): HTMLElement[] {
  return Array.from(document.querySelectorAll<HTMLElement>('.el-dropdown [aria-expanded="true"]'))
}

/**
 * Element Plus 下拉仍有展开实例时，@show / 焦点圈会把焦点拉回它的菜单节点。
 * 只发一次外部点击让各下拉的 click-outside 公共处理同时关闭它们，再等展开状态真正落下，
 * 绝不重复 click 触发按钮，避免和 hide-after 定时器交错后把下拉重新点开。
 */
function closeOpenElementDropdowns(): Promise<void> {
  if (openDropdownTriggers().length === 0) return Promise.resolve()

  const eventInit = { bubbles: true, cancelable: true, button: 0 }
  document.body.dispatchEvent(new PointerEvent('pointerdown', { ...eventInit, pointerType: 'mouse' }))
  document.body.dispatchEvent(new MouseEvent('mousedown', eventInit))
  document.body.dispatchEvent(new MouseEvent('mouseup', eventInit))
  document.body.dispatchEvent(new MouseEvent('click', eventInit))

  return new Promise(resolve => {
    const deadline = Date.now() + 300
    const check = () => {
      if (openDropdownTriggers().length === 0 || Date.now() >= deadline) {
        resolve()
        return
      }
      setTimeout(check, 10)
    }
    setTimeout(check, 0)
  })
}

async function reposition() {
  await nextTick()
  const menu = menuRef.value
  if (!menu || !visible.value) return
  const rect = menu.getBoundingClientRect()
  const next = computeContextMenuPosition(
    anchorX,
    anchorY,
    rect.width,
    rect.height,
    window.innerWidth,
    window.innerHeight
  )
  posX.value = next.x
  posY.value = next.y
  positioned.value = true
  if (needsFocus) {
    // 等 visibility: visible 真正落到 DOM 后再聚焦，隐藏元素调用 focus() 会被浏览器忽略
    await nextTick()
    if (!visible.value || !menuRef.value) return
    menuRef.value.focus({ preventScroll: true })
    needsFocus = false
  }
}

async function open(x: number, y: number) {
  const sequence = ++openSequence
  if (openDropdownTriggers().length > 0) {
    await closeOpenElementDropdowns()
    if (sequence !== openSequence) return
  }

  window.dispatchEvent(new CustomEvent(CONTEXT_MENU_OPEN_EVENT, { detail: menuToken }))

  const active = document.activeElement
  const focusInsideMenu = active instanceof Node && !!menuRef.value?.contains(active)
  if (!visible.value && !focusInsideMenu) {
    previousFocus = active instanceof HTMLElement ? active : null
  }
  anchorX = x
  anchorY = y
  zIndex.value = nextZIndex()
  keyboardNav.value = false
  needsFocus = true
  positioned.value = false
  visible.value = true
  void reposition()
}

function close(restoreFocus = false) {
  if (!visible.value) return
  openSequence += 1
  visible.value = false
  positioned.value = false
  needsFocus = false
  const target = previousFocus
  if (restoreFocus) {
    previousFocus = null
    if (target?.isConnected) {
      nextTick(() => target.focus({ preventScroll: true }))
    }
  }
}

watch(visible, (openState) => {
  if (openState) addGlobalListeners()
  else removeGlobalListeners()
})

watch(() => props.items, () => {
  if (visible.value) void reposition()
})

function enabledButtons(): HTMLButtonElement[] {
  return Array.from(
    menuRef.value?.querySelectorAll<HTMLButtonElement>('.app-context-menu__item:not(:disabled)') ?? []
  )
}

function focusAt(index: number) {
  const buttons = enabledButtons()
  if (buttons.length === 0) return
  const target = buttons[(index + buttons.length) % buttons.length]
  keyboardNav.value = true
  target.focus({ preventScroll: true })
}

function handleMenuKeydown(event: KeyboardEvent) {
  const buttons = enabledButtons()
  if (buttons.length === 0) return
  const currentIndex = buttons.findIndex(button => button === document.activeElement)

  switch (event.key) {
    case 'ArrowDown':
      event.preventDefault()
      event.stopPropagation()
      focusAt(currentIndex < 0 ? 0 : currentIndex + 1)
      break
    case 'ArrowUp':
      event.preventDefault()
      event.stopPropagation()
      focusAt(currentIndex < 0 ? buttons.length - 1 : currentIndex - 1)
      break
    case 'Home':
      event.preventDefault()
      event.stopPropagation()
      focusAt(0)
      break
    case 'End':
      event.preventDefault()
      event.stopPropagation()
      focusAt(buttons.length - 1)
      break
  }
}

function runItem(item: AppMenuItem) {
  if (item.disabled) return
  close(false)
  item.action()
}

onBeforeUnmount(() => {
  removeGlobalListeners()
})

defineExpose({ open, close })
</script>

<template>
  <Teleport to="body">
    <div
      v-if="visible"
      ref="menuRef"
      class="app-context-menu"
      :class="{ 'is-keyboard-nav': keyboardNav }"
      :style="{
        left: `${posX}px`,
        top: `${posY}px`,
        zIndex,
        visibility: positioned ? 'visible' : 'hidden'
      }"
      role="menu"
      :aria-label="props.ariaLabel"
      tabindex="-1"
      @contextmenu.prevent
      @keydown="handleMenuKeydown"
      @pointermove="keyboardNav = false"
    >
      <template v-for="item in items" :key="item.key">
        <div v-if="item.divided" class="app-context-menu__separator" role="separator" />
        <button
          type="button"
          class="app-context-menu__item"
          :class="{ 'is-danger': item.danger }"
          role="menuitem"
          :disabled="item.disabled"
          @click="runItem(item)"
          @keydown.enter.prevent="runItem(item)"
        >
          <span class="app-context-menu__icon">
            <el-icon :size="14"><component :is="item.icon" /></el-icon>
          </span>
          <span class="app-context-menu__label">{{ item.label }}</span>
        </button>
      </template>
    </div>
  </Teleport>
</template>

<style scoped lang="scss">
.app-context-menu {
  position: fixed;
  min-width: 196px;
  max-width: calc(100vw - 16px);
  max-height: calc(100vh - 16px);
  overflow-y: auto;
  padding: 5px;
  border: 1px solid var(--border-strong);
  border-radius: var(--radius-md);
  background: var(--surface-overlay);
  color: var(--text-1);
  box-shadow: var(--shadow-md), 0 12px 28px rgba(0, 0, 0, 0.1);
  font-family: var(--font-ui);
  font-size: 12.5px;
  line-height: 1.4;
  user-select: none;
  outline: none;
}

.app-context-menu__item {
  display: flex;
  align-items: center;
  gap: 9px;
  width: 100%;
  min-height: 29px;
  padding: 5px 12px 5px 9px;
  border: 0;
  border-radius: var(--radius-xs);
  background: transparent;
  color: var(--text-2);
  font: inherit;
  font-size: 12.5px;
  text-align: left;
  white-space: nowrap;
  cursor: default;

  &:focus,
  &:focus-visible {
    outline: none;
  }

  &:disabled {
    color: var(--text-4);
    cursor: default;
    opacity: 0.72;
  }

  &.is-danger:not(:disabled) {
    color: var(--el-color-danger);
  }
}

.app-context-menu:not(.is-keyboard-nav) .app-context-menu__item:not(:disabled):hover {
  background: var(--surface-3);
  color: var(--text-1);
}

.app-context-menu.is-keyboard-nav .app-context-menu__item:not(:disabled):focus {
  background: var(--surface-3);
  color: var(--text-1);
}

.app-context-menu:not(.is-keyboard-nav) .app-context-menu__item.is-danger:not(:disabled):hover,
.app-context-menu.is-keyboard-nav .app-context-menu__item.is-danger:not(:disabled):focus {
  background: var(--el-color-danger-light-9);
  color: var(--el-color-danger);
}

.app-context-menu__icon {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 18px;
  flex-shrink: 0;
  color: inherit;

  :deep(svg) {
    width: 14px;
    height: 14px;
  }
}

.app-context-menu__label {
  overflow: hidden;
  text-overflow: ellipsis;
}

.app-context-menu__separator {
  height: 1px;
  margin: 4px 6px;
  background: var(--border-subtle);
}
</style>
