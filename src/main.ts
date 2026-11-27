import { createApp } from "vue";
// 模板组件样式由 unplugin-vue-components 的 ElementPlusResolver 按需注入；
// 这里只补显式 import 的函数式组件与 v-loading 指令的样式（显式导入不触发 resolver）
import "element-plus/es/components/message/style/css";
import "element-plus/es/components/message-box/style/css";
import "element-plus/es/components/notification/style/css";
import "element-plus/es/components/loading/style/css";
import "element-plus/theme-chalk/dark/css-vars.css";
import "./styles/index.scss";
import App from "./App.vue";

createApp(App).mount("#app");
