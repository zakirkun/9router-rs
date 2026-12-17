import { api } from '$lib/api';

export interface LocaleOption {
  code: string;
  label: string;
  short: string;
}

export const LOCALES: LocaleOption[] = [
  { code: 'en', label: 'English', short: 'EN' },
  { code: 'id', label: 'Bahasa Indonesia', short: 'ID' },
  { code: 'zh', label: '中文', short: 'ZH' },
  { code: 'ja', label: '日本語', short: 'JA' },
  { code: 'vi', label: 'Tiếng Việt', short: 'VI' },
  { code: 'es', label: 'Español', short: 'ES' }
];

const MESSAGES: Record<string, Record<string, string>> = {
  en: {
    'nav.group.monitor': 'Monitor',
    'nav.group.routing': 'Routing',
    'nav.group.tools': 'Tools & Access',
    'nav.overview': 'Overview',
    'nav.usage': 'Usage & Spend',
    'nav.providers': 'Providers',
    'nav.combos': 'Model Combos',
    'nav.models': 'Models & Cooldowns',
    'nav.translator': 'Translator',
    'nav.keys': 'API Keys',
    'nav.settings': 'Settings',
    'nav.publicStatus': 'Model Status Board',
    'nav.signIn': 'Sign In',
    'nav.signOut': 'Sign Out',
    'nav.openDashboard': 'Open Dashboard',
    'status.operational': 'Operational',
    'status.cooldown': 'Cooldown',
    'status.degraded': 'Degraded',
    'status.partial': 'Partial Cooldown',
    'status.catalog': 'Catalog',
    'status.unconfigured': 'Awaiting Provider',
    'status.allOperational': 'All Systems Operational',
    'status.live': 'Live',
    'status.connecting': 'Syncing',
    'common.search': 'Search',
    'common.refresh': 'Refresh',
    'common.copy': 'Copy',
    'common.copied': 'Copied',
    'common.save': 'Save',
    'common.cancel': 'Cancel',
    'common.delete': 'Delete',
    'common.close': 'Close',
    'common.commandHint': 'Jump to page, model, or action…',
    'landing.title': 'Model Status & Routing Board',
    'landing.subtitle': 'Real-time availability, provider health, and drop-in protocol endpoints served directly by the local 9Router gateway.',
    'landing.endpointsTitle': 'Drop-in Endpoints & Quick Connect',
    'landing.setupNotice': 'Gateway is online. Connect a provider account in the Dashboard to switch catalog previews into live routable models.'
  },
  id: {
    'nav.group.monitor': 'Pantau',
    'nav.group.routing': 'Perutean',
    'nav.group.tools': 'Alat & Akses',
    'nav.overview': 'Ringkasan',
    'nav.usage': 'Penggunaan & Biaya',
    'nav.providers': 'Provider',
    'nav.combos': 'Kombo Model',
    'nav.models': 'Model & Cooldown',
    'nav.translator': 'Penerjemah',
    'nav.keys': 'Kunci API',
    'nav.settings': 'Pengaturan',
    'nav.publicStatus': 'Status Model Publik',
    'nav.signIn': 'Masuk',
    'nav.signOut': 'Keluar',
    'nav.openDashboard': 'Buka Dashboard',
    'status.operational': 'Operasional',
    'status.cooldown': 'Cooldown',
    'status.degraded': 'Terganggu',
    'status.partial': 'Sebagian Cooldown',
    'status.catalog': 'Katalog',
    'status.unconfigured': 'Belum Ada Provider',
    'status.allOperational': 'Semua Sistem Operasional',
    'status.live': 'Langsung',
    'status.connecting': 'Sinkronisasi',
    'common.search': 'Cari',
    'common.refresh': 'Muat Ulang',
    'common.copy': 'Salin',
    'common.copied': 'Disalin',
    'common.save': 'Simpan',
    'common.cancel': 'Batal',
    'common.delete': 'Hapus',
    'common.close': 'Tutup',
    'common.commandHint': 'Buka halaman, cari model, atau aksi cepat…',
    'landing.title': 'Status Model & Papan Perutean',
    'landing.subtitle': 'Ketersediaan real-time, kesehatan provider, dan endpoint protokol langsung dari gateway 9Router lokal.',
    'landing.endpointsTitle': 'Endpoint Langsung & Koneksi Cepat',
    'landing.setupNotice': 'Gateway aktif. Tambahkan akun provider di Dashboard untuk mengaktifkan perutean model secara langsung.'
  },
  zh: {
    'nav.group.monitor': '监控',
    'nav.group.routing': '路由',
    'nav.group.tools': '工具与访问',
    'nav.overview': '总览',
    'nav.usage': '用量与费用',
    'nav.providers': '服务商',
    'nav.combos': '模型组合',
    'nav.models': '模型与冷却',
    'nav.translator': '协议转换',
    'nav.keys': 'API 密钥',
    'nav.settings': '设置',
    'nav.publicStatus': '模型状态看板',
    'nav.signIn': '登录',
    'nav.signOut': '退出',
    'nav.openDashboard': '进入控制台',
    'status.operational': '正常',
    'status.cooldown': '冷却中',
    'status.degraded': '异常',
    'status.partial': '部分冷却',
    'status.catalog': '目录',
    'status.unconfigured': '待配置服务商',
    'status.allOperational': '所有系统运行正常',
    'status.live': '实时',
    'status.connecting': '同步中',
    'common.search': '搜索',
    'common.refresh': '刷新',
    'common.copy': '复制',
    'common.copied': '已复制',
    'common.save': '保存',
    'common.cancel': '取消',
    'common.delete': '删除',
    'common.close': '关闭',
    'common.commandHint': '跳转页面、搜索模型或执行操作…',
    'landing.title': '模型状态与路由看板',
    'landing.subtitle': '由本地 9Router 网关实时提供的模型可用性、服务商健康状态与即插即用协议端点。',
    'landing.endpointsTitle': '兼容端点与快速接入',
    'landing.setupNotice': '网关已在线。请在控制台中添加服务商凭据以启用实时路由。'
  },
  ja: {
    'nav.group.monitor': 'モニター',
    'nav.group.routing': 'ルーティング',
    'nav.group.tools': 'ツールとアクセス',
    'nav.overview': '概要',
    'nav.usage': '使用量とコスト',
    'nav.providers': 'プロバイダー',
    'nav.combos': 'モデルコンボ',
    'nav.models': 'モデルとクールダウン',
    'nav.translator': 'トランスレーター',
    'nav.keys': 'APIキー',
    'nav.settings': '設定',
    'nav.publicStatus': 'モデルステータス',
    'nav.signIn': 'ログイン',
    'nav.signOut': 'ログアウト',
    'nav.openDashboard': 'ダッシュボードを開く',
    'status.operational': '稼働中',
    'status.cooldown': 'クールダウン',
    'status.degraded': '障害',
    'status.partial': '一部制限中',
    'status.catalog': 'カタログ',
    'status.unconfigured': 'プロバイダー未設定',
    'status.allOperational': '全システム正常稼働中',
    'status.live': 'ライブ',
    'status.connecting': '同期中',
    'common.search': '検索',
    'common.refresh': '更新',
    'common.copy': 'コピー',
    'common.copied': 'コピー完了',
    'common.save': '保存',
    'common.cancel': 'キャンセル',
    'common.delete': '削除',
    'common.close': '閉じる',
    'common.commandHint': 'ページ移動、モデル検索、またはアクション…',
    'landing.title': 'モデルステータス＆ルーティングボード',
    'landing.subtitle': 'ローカル 9Router ゲートウェイから提供されるリアルタイムの稼働状況と互換エンドポイント。',
    'landing.endpointsTitle': '互換エンドポイント＆クイック接続',
    'landing.setupNotice': 'ゲートウェイはオンラインです。ダッシュボードでプロバイダーを追加するとライブモデルが有効になります。'
  },
  vi: {
    'nav.group.monitor': 'Giám sát',
    'nav.group.routing': 'Định tuyến',
    'nav.group.tools': 'Công cụ & Truy cập',
    'nav.overview': 'Tổng quan',
    'nav.usage': 'Sử dụng & Chi phí',
    'nav.providers': 'Nhà cung cấp',
    'nav.combos': 'Combo Mô hình',
    'nav.models': 'Mô hình & Cooldown',
    'nav.translator': 'Bộ chuyển đổi',
    'nav.keys': 'Khóa API',
    'nav.settings': 'Cài đặt',
    'nav.publicStatus': 'Trạng thái Mô hình',
    'nav.signIn': 'Đăng nhập',
    'nav.signOut': 'Đăng xuất',
    'nav.openDashboard': 'Mở Bảng điều khiển',
    'status.operational': 'Hoạt động',
    'status.cooldown': 'Tạm nghỉ',
    'status.degraded': 'Gián đoạn',
    'status.partial': 'Tạm nghỉ một phần',
    'status.catalog': 'Danh mục',
    'status.unconfigured': 'Chờ cấu hình',
    'status.allOperational': 'Mọi hệ thống hoạt động tốt',
    'status.live': 'Trực tiếp',
    'status.connecting': 'Đang đồng bộ',
    'common.search': 'Tìm kiếm',
    'common.refresh': 'Làm mới',
    'common.copy': 'Sao chép',
    'common.copied': 'Đã chép',
    'common.save': 'Lưu',
    'common.cancel': 'Hủy',
    'common.delete': 'Xóa',
    'common.close': 'Đóng',
    'common.commandHint': 'Chuyển trang, tìm mô hình hoặc thao tác…',
    'landing.title': 'Bảng Trạng thái & Định tuyến Mô hình',
    'landing.subtitle': 'Tình trạng khả dụng theo thời gian thực, sức khỏe nhà cung cấp và endpoint tương thích từ 9Router.',
    'landing.endpointsTitle': 'Endpoint Tương thích & Kết nối nhanh',
    'landing.setupNotice': 'Cổng đã sẵn sàng. Thêm tài khoản nhà cung cấp trong Bảng điều khiển để bật định tuyến trực tiếp.'
  },
  es: {
    'nav.group.monitor': 'Monitoreo',
    'nav.group.routing': 'Enrutamiento',
    'nav.group.tools': 'Herramientas y Acceso',
    'nav.overview': 'Resumen',
    'nav.usage': 'Uso y Costo',
    'nav.providers': 'Proveedores',
    'nav.combos': 'Combos de Modelos',
    'nav.models': 'Modelos y Cooldowns',
    'nav.translator': 'Traductor',
    'nav.keys': 'Claves API',
    'nav.settings': 'Ajustes',
    'nav.publicStatus': 'Estado de Modelos',
    'nav.signIn': 'Iniciar sesión',
    'nav.signOut': 'Cerrar sesión',
    'nav.openDashboard': 'Abrir Panel',
    'status.operational': 'Operativo',
    'status.cooldown': 'En espera',
    'status.degraded': 'Degradado',
    'status.partial': 'Espera parcial',
    'status.catalog': 'Catálogo',
    'status.unconfigured': 'Sin proveedor',
    'status.allOperational': 'Todos los sistemas operativos',
    'status.live': 'En vivo',
    'status.connecting': 'Sincronizando',
    'common.search': 'Buscar',
    'common.refresh': 'Actualizar',
    'common.copy': 'Copiar',
    'common.copied': 'Copiado',
    'common.save': 'Guardar',
    'common.cancel': 'Cancelar',
    'common.delete': 'Eliminar',
    'common.close': 'Cerrar',
    'common.commandHint': 'Ir a una página, buscar modelo o acción…',
    'landing.title': 'Estado de Modelos y Enrutamiento',
    'landing.subtitle': 'Disponibilidad en tiempo real, estado de proveedores y endpoints compatibles directamente desde 9Router.',
    'landing.endpointsTitle': 'Endpoints y Conexión Rápida',
    'landing.setupNotice': 'La pasarela está en línea. Conecta un proveedor en el Panel para enrutar modelos en vivo.'
  }
};

class I18nStore {
  locale = $state<string>('en');
  private initialized = false;

  async init() {
    if (this.initialized || typeof window === 'undefined') return;
    this.initialized = true;
    try {
      const res = await api.getLocale();
      if (res.locale) {
        const normalized = res.locale.toLowerCase().startsWith('zh')
          ? 'zh'
          : res.locale.toLowerCase();
        if (MESSAGES[normalized]) {
          this.locale = normalized;
          document.documentElement.lang = normalized;
        }
      }
    } catch {
      // Keep default 'en' silently if offline
    }
  }

  async setLocale(code: string) {
    const next = MESSAGES[code] ? code : 'en';
    this.locale = next;
    if (typeof document !== 'undefined') {
      document.documentElement.lang = next;
    }
    try {
      await api.setLocale(next);
    } catch {
      // Non-fatal if persistence fails
    }
  }

  t(key: string): string {
    return MESSAGES[this.locale]?.[key] ?? MESSAGES.en[key] ?? key;
  }
}

export const i18n = new I18nStore();
