import type { ApiCatalogSkillEntry } from './models';

// The catalog serializer omits lifecycle fields with default values.
export type CatalogSkillWire = Pick<ApiCatalogSkillEntry, 'id' | 'name' | 'description' | 'source' | 'tags'>
  & Partial<ApiCatalogSkillEntry>;

export function catalogSkillEntry(skill: CatalogSkillWire): ApiCatalogSkillEntry {
  const tools = skill.tools ?? [];
  if (!Array.isArray(tools) || !tools.every(tool => typeof tool === 'string')) {
    throw new Error(`Invalid tools list for catalog skill '${skill.id}'.`);
  }
  return {
    ...skill,
    tools,
    recommended_ref: skill.recommended_ref ?? null,
    risk: skill.risk ?? null,
    requires_mcp: skill.requires_mcp ?? false,
    writes_user_level_config: skill.writes_user_level_config ?? false,
    mandatory: skill.mandatory ?? false,
    category: skill.category ?? null,
    targets: skill.targets ?? {},
  };
}

export function skillSupportsTool(tools: readonly string[], tool: string): boolean {
  return tools.length === 0 || tools.includes(tool);
}
