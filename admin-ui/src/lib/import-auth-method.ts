export type ImportAuthMethod = 'social' | 'idc' | 'external_idp'

interface ImportAuthMethodInput {
  /** 导入源给出的 authMethod 原始值（如 IdC / social / external_idp） */
  rawAuthMethod?: string
  /** 导入源给出的 provider / idp（如 BuilderId / Enterprise / Google / Github） */
  provider?: string
  clientId?: string
  clientSecret?: string
  /** 是否具备 external_idp 特征（显式 tokenEndpoint、可推断出 Microsoft issuer 等） */
  hasExternalIdpHint?: boolean
}

function includesAny(value: string | undefined, keywords: string[]): boolean {
  if (!value) return false
  const lower = value.toLowerCase()
  return keywords.some(keyword => lower.includes(keyword))
}

/**
 * 判定导入凭据的刷新方式。
 *
 * 优先级：external_idp 特征 > 显式 authMethod > provider 语义 > client 凭据。
 *
 * 导入源的 authMethod 描述的是「用什么登录」，不总等于「refreshToken 走哪个刷新端点」：
 * BuilderId / Enterprise / AWS IdC 账号可能被标成 social，但其 refreshToken 必须走
 * AWS OIDC 端点刷新（需 clientId + clientSecret）；反过来真·社交登录（Google/GitHub）
 * 的导出也可能附带 clientId/clientSecret，必须忽略以免误判成 idc。
 */
export function resolveImportAuthMethod(input: ImportAuthMethodInput): ImportAuthMethod {
  const raw = input.rawAuthMethod?.trim().toLowerCase()
  const provider = input.provider?.trim()
  const hasClientCreds = Boolean(input.clientId && input.clientSecret)

  if (
    includesAny(raw, ['external_idp', 'external-idp', 'externalidp']) ||
    input.hasExternalIdpHint ||
    includesAny(provider, ['external', 'microsoft', 'entra', 'azure'])
  ) {
    return 'external_idp'
  }

  if (raw === 'idc' || raw === 'builder-id' || raw === 'builderid' || raw === 'iam') {
    return 'idc'
  }

  const isIdcProvider = includesAny(provider, ['builderid', 'builder-id', 'enterprise', 'awsidc', 'idc', 'iam'])
  if (isIdcProvider && hasClientCreds) {
    return 'idc'
  }

  if (includesAny(provider, ['google', 'github'])) {
    return 'social'
  }

  // Builder ID 的 refreshToken 只能走 AWS OIDC 刷新：缺 client 凭据时仍判为 idc，
  // 交由调用方给出明确的缺参提示，而不是误走 social 端点后报一个难懂的 400
  if (includesAny(provider, ['builderid', 'builder-id'])) {
    return 'idc'
  }

  if (raw === 'social') {
    return 'social'
  }

  return hasClientCreds ? 'idc' : 'social'
}

/** idc 模式缺 clientId / clientSecret 时的提示文案 */
export const IDC_MISSING_CLIENT_CREDS_MESSAGE =
  'IdC / Builder ID 账号需要同时提供 clientId 和 clientSecret' +
  '（Kiro IDE 的 kiro-auth-token.json 不含这两项，需从同目录 <clientIdHash>.json 中取出补上）'
