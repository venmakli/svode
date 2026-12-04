import { invokeRuntime,invokeLinkedSession } from "@/platform/runtime/client";
import type { SearchResponseDto, SearchScopeDto } from "./search-types";

export interface SearchProjectPagesByTitleInputDto extends Record<
  string,
  unknown
> {
  projectPath: string;
  query: string;
  limit?: number;
  scope?: SearchScopeDto;
}

export function searchProjectPagesByTitle(
  input: SearchProjectPagesByTitleInputDto,lease?:string,
): Promise<SearchResponseDto> {
  if(lease)return invokeLinkedSession<SearchResponseDto>(lease,"search_project_pages_by_title",input);
  return invokeRuntime<SearchResponseDto>(
    "search_project_pages_by_title",
    input,
  );
}
