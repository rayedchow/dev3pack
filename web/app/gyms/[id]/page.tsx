import { notFound } from "next/navigation";
import { GymWorkshop } from "@/components/GymWorkshop";
import { RegisteredGym } from "@/components/RegisteredGym";
import { ApiUnavailable } from "@/components/ApiUnavailable";
import { ApiError, apiErrorMessage, apiGet } from "@/lib/api-server";
import type { GymViewResponse } from "@/lib/api-types";
import { realms } from "@/lib/realms";

export default async function GymPage({
  params,
  searchParams,
}: {
  params: Promise<{ id: string }>;
  searchParams: Promise<{ seed?: string }>;
}) {
  const { id } = await params;
  const { seed } = await searchParams;
  let view: GymViewResponse;
  try {
    view = await apiGet<GymViewResponse>(`/api/gyms/${encodeURIComponent(id)}/view`);
  } catch (error) {
    if (error instanceof ApiError && error.status === 404) notFound();
    return <ApiUnavailable what="this Gym" reason={apiErrorMessage(error)} />;
  }
  if (view.kind === "atlas") {
    const gym = view.gym;
    return <GymWorkshop seed={seed} key={id} gym={gym} realm={realms.find((row) => row.id === gym.realm)!} />;
  }
  return <RegisteredGym gym={view.gym} />;
}
