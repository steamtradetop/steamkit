# steamkit

Steam 饰品交易的**基础动作库**（MIT）。

只做「手」做的事，不做「脑」做的事。

## 边界

| 属于本库（动作） | 不属于本库（决策） |
|---|---|
| Steam 登录 / SDA 确认 | 多账号编排、账号池调度 |
| 库存读取与解析 | 代理池分配策略 |
| 上架 / 改价 / 撤单 | 策略决策（利润率、分层、冷却、定价口径） |
| 自动发货 / 求购收货 | 中心同步、Web 平台、计费 |
| 报价接受与确认 | 误操作风控策略（各使用方自行实现） |
| 行情读取与最低价比价 | 数据积累与历史盘口 |

原则：**同一个动作给谁用都一样，可以共用；要不要做、对谁做，必须由使用方自己决定。**

## 为什么是 MIT

三个上层产品共用这一份基础动作：

- 公开仓 `steamautotrade`（AGPL-3.0-or-later，单账号版）
- 私有仓 `pro_steam` 的平台版与自用版（闭源）

AGPL 会传染到依赖它的闭源产品，导致私有仓必须整体开源。MIT 不传染，公开仓与私有仓才能合法共用同一份代码。

## 依赖方向

```
        steam-kit（本仓，MIT）
          ↑                    ↑
   公开仓（AGPL）          私有仓（闭源）
```

只有一条方向：使用方依赖本库。本库不得依赖任何一方，也不得依赖私有基础库。

## 已实现的动作

代码源头是私有仓 `pro_steam/crates/steam` 的原子动作部分，按「只做减法、不新增独立实现」的纪律裁剪。

| 模块 | 动作 |
|---|---|
| `login` | Steam 登录全流程（RSA）、SDA 解密/加密、TOTP 验证码、cookie 合并 |
| `inventory` | 多游戏 × context2/16 库存扫描，assets / rgInventory 双格式解析 |
| `market` | 上架、撤单、context 映射（`sellitem` / `removelisting`） |
| `market::actions` | 新版市场 API 底层：`/market/actions` 查询、同账号限速、429 退避、SSR 绕行 |
| `market::orders` | 在售挂单扫描、求购单扫描、钱包余额 |
| `trade` | SDA 确认整套（验证码/确认密钥/拉列表/批量确认/详情）、发报价、接受报价、接受好友 |
| `buff` | 在售/求购读取、改价、上架、撤单、求购预览+下单、开店 |

凭据一律由调用方传入；存储、日志、代理选择、cookie 落库、重试与风控策略全部留给使用方。

## 符号命名规约

本库所有公开符号都带固定前缀，**与使用方（私有仓、公开仓旧代码）现有名字刻意错开**，这样接入时可以逐个动作替换，两边的旧实现与新库长期并存也不会撞名：

| 类别 | 前缀 | 例子 |
|---|---|---|
| 类型 / trait | `Kit` | `KitMarketClient`、`KitInventoryScanner`、`KitLogger` |
| 自由函数 | `kit_` | `kit_parse_inventory_body`、`kit_decrypt_sda` |
| 常量 | `KIT_` | `KIT_CONTEXT_SELLING` |
| 错误 | `Kit` | `KitError`、`KitResult<T>`、`KitLoginError` |

方法名不加前缀（挂在各自的 client 类型上），保持与协议动作同名。

例外：`login::proto` 下的 protobuf 类型保留协议原名（`CAuthenticationBeginAuthSessionViaCredentialsRequest` 等），改名会偏离 Steam 协议定义；它们是 prost 生成物，只在本库内部与 `login::proto` 命名空间里使用。

## 协议

MIT，见 `LICENSE`。
