<script setup lang="ts">
import { ElConfigProvider } from 'element-plus'
import zhCn from 'element-plus/es/locale/lang/zh-cn'
import HomeView from './HomeView.vue'
</script>

<template>
  <ElConfigProvider :locale="zhCn">
    <HomeView />
  </ElConfigProvider>
</template>
