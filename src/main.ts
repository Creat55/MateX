import { createApp } from "vue";
import { createPinia } from "pinia";
import App from "./App.vue";
import router from "./router";
import i18n, { initI18n } from "./i18n";
import 'virtual:uno.css'

const app = createApp(App)
app.use(createPinia())
app.use(router)
app.use(i18n)

// 从后端加载翻译后再挂载，确保首帧即有正确语言
initI18n().finally(() => {
  app.mount("#app");
});
