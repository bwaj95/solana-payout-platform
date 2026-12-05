import bs58 from "bs58";

export type SignMessage = (
  message: Uint8Array
) => Promise<Uint8Array> | Uint8Array;

export type ChallengeResponse = {
  challengeId: string;
  walletAddress: string;
  message: string;
  expiresAt: string;
};

export type SessionResponse = {
  sessionId: string;
  walletAddress: string;
  accessToken: string;
  tokenType: string;
  expiresAt: string;
};

export type OrganizationResponse = {
  organizationId: string;
  name: string;
  status: string;
  createdAt: string;
  updatedAt: string;
};

export type OrganizationListResponse = {
  organizations: OrganizationResponse[];
  nextCursor: string | null;
};

export type OrganizationMemberResponse = {
  organizationId: string;
  memberId: string;
  displayName: string;
  externalReference: string | null;
  requestedAuthorizedWallet: string;
  requestedRoles: number;
  lifecycleStatus: string;
  createdAt: string;
  updatedAt: string;
};

export type CreateOrganizationRequest = {
  name: string;
  ownerDisplayName: string;
  ownerExternalReference?: string | null;
};

export type CreateOrganizationResponse = {
  organization: OrganizationResponse;
  ownerMember: OrganizationMemberResponse;
};

export type OrganizationChainAccountResponse = {
  cluster: string;
  programId: string;
  organizationPda: string;
  creatorWallet: string;
  ownerMemberPda: string;
  paused: boolean;
  bump: number;
  observedSlot: number;
  observedCommitment: string;
  firstObservedAt: string;
  lastSyncedAt: string;
};

export type LatestSubmissionResponse = {
  submissionStatus: string;
  transactionSignature: string;
  reconciliationStatus: string | null;
};

export type InitializationDetailResponse = {
  ownerMemberId: string;
  latestSubmission: LatestSubmissionResponse | null;
};

export type OrganizationDetailResponse = {
  organization: OrganizationResponse;
  chainAccount: OrganizationChainAccountResponse | null;
  initializationDetail: InitializationDetailResponse;
};

export type InitializationSubmissionRequest = {
  idempotencyKey: string;
  transactionSignature: string;
  lastValidBlockHeight: number;
  submissionStatus: "submitted" | "unknown";
};

export type InitializationSubmissionResponse = {
  submissionId: number;
  idempotencyKey: string;

  organizationId: string;
  ownerMemberId: string;

  organizationStatus: string;
  ownerMemberStatus: string;

  transactionSignature: string;
  lastValidBlockHeight: number;
  submissionStatus: string;

  createdAt: string;
  updatedAt: string;
};

type ErrorResponse = {
  error?: {
    code?: string;
    message?: string;
  };
};

export class PayoutApiError extends Error {
  constructor(
    public readonly status: number,
    public readonly code: string,
    message: string,
    public readonly body: unknown
  ) {
    super(message);
    this.name = "PayoutApiError";
  }
}

type ApiRequest = {
  method: "GET" | "POST";
  path: string;
  accessToken?: string;
  body?: unknown;
};

export class PayoutApiClient {
  private readonly baseUrl: string;

  constructor(baseUrl: string) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");

    if (this.baseUrl.length === 0) {
      throw new Error("API base URL cannot be empty");
    }
  }

  private async request<T>(request: ApiRequest): Promise<T> {
    const headers: Record<string, string> = {
      accept: "application/json",
    };

    if (request.body != undefined) {
      headers["content-type"] = "application/json";
    }

    if (request.accessToken != undefined) {
      headers["authorization"] = `Bearer ${request.accessToken}`;
    }

    const path = request.path.replace(/^\/+/, "");
    const response = await fetch(`${this.baseUrl}/${path}`, {
      method: request.method,
      headers,
      body:
        request.body === undefined ? undefined : JSON.stringify(request.body),
    });

    const responseText = await response.text();

    if (!response.ok) {
      let errorBody: unknown = null;

      /*
       * Try to get the backend's structured error.
       * JSON is not mandatory for an already-failed HTTP response.
       * Preserve HTTP error body if not.
       */
      if (responseText.length > 0) {
        try {
          errorBody = JSON.parse(responseText);
        } catch (error) {
          errorBody = responseText;
        }
      }

      throw new PayoutApiError(
        response.status,
        "api_request_failed",
        `APIP request failed with status ${response.status}`,
        errorBody
      );
    }

    /*
     * From this point onward, we know it is a successful HTTP response.
     * Our current successful endpoints promise JSON.
     */
    if (responseText.length === 0) {
      throw new PayoutApiError(
        response.status,
        "empty_api_response",
        "Successful response did not contain JSON",
        null
      );
    }

    let responseBody: unknown = null;

    try {
      responseBody = JSON.parse(responseText);
    } catch {
      throw new PayoutApiError(
        response.status,
        "invalid_json_response",
        "Successful response contained invalid JSON",
        responseText
      );
    }

    return responseBody as T;
  }

  public async requestChallenge(
    walletAddress: string
  ): Promise<ChallengeResponse> {
    let response = this.request<ChallengeResponse>({
      method: "POST",
      path: "api/v1/auth/challenge",
      body: {
        walletAddress,
      },
    });

    return response;
  }

  public async verifyChallenge(input: {
    challengeId: string;
    walletAddress: string;
    signature: string;
  }): Promise<SessionResponse> {
    let response = this.request<SessionResponse>({
      method: "POST",
      path: "api/v1/auth/verify",
      body: input,
    });

    return response;
  }

  public async authenticateWallet(input: {
    walletAddress: string;
    signMessage: SignMessage;
  }): Promise<SessionResponse> {
    const challenge = await this.requestChallenge(input.walletAddress);

    if (challenge.walletAddress !== input.walletAddress) {
      throw new Error("Authentication challenge belongs to a different wallet");
    }

    const messageBytes = new TextEncoder().encode(challenge.message);
    const signatureBytes = await input.signMessage(messageBytes);

    if (signatureBytes.length !== 64) {
      throw new Error(
        `Expected a 64-byte Ed25519 signature, received ${signatureBytes.length} bytes`
      );
    }

    let signature = bs58.encode(signatureBytes);

    const session = await this.verifyChallenge({
      challengeId: challenge.challengeId,
      walletAddress: challenge.walletAddress,
      signature,
    });

    if (session.walletAddress !== input.walletAddress) {
      throw new Error("Authenticated session belongs to a different wallet");
    }

    if (
      typeof session.accessToken !== "string" ||
      session.accessToken.length === 0
    ) {
      throw new Error("Authentication did not return an access token");
    }

    return session;
  }

  public async createOrganization(input: {
    accessToken: string;
    request: CreateOrganizationRequest;
  }): Promise<CreateOrganizationResponse> {
    return this.request<CreateOrganizationResponse>({
      method: "POST",
      path: "/api/v1/organizations",
      accessToken: input.accessToken,
      body: input.request,
    });
  }

  public async recordInitializationSubmission(input: {
    accessToken: string;
    organizationId: string;
    request: InitializationSubmissionRequest;
  }): Promise<InitializationSubmissionResponse> {
    return this.request<InitializationSubmissionResponse>({
      method: "POST",
      path: `api/v1/organizations/${input.organizationId}/initialization-submissions`,
      accessToken: input.accessToken,
      body: input.request,
    });
  }

  public async getOrganization(input: {
    accessToken: string;
    organizationId: string;
  }): Promise<OrganizationDetailResponse> {
    return this.request<OrganizationDetailResponse>({
      method: "GET",
      path: `/api/v1/organizations/${input.organizationId}`,
      accessToken: input.accessToken,
    });
  }

  public async listOrganizations(input: {
    accessToken: string;
    limit?: number;
    cursor?: string;
  }): Promise<OrganizationListResponse> {
    const query = new URLSearchParams();

    if (input.limit !== undefined) {
      query.set("limit", String(input.limit));
    }

    if (input.cursor !== undefined) {
      query.set("cursor", input.cursor);
    }

    const queryString = query.toString();

    let path =
      queryString.length > 0
        ? `/api/v1/organizations?${queryString}`
        : `/api/v1/organizations`;

    return this.request<OrganizationListResponse>({
      method: "GET",
      path,
      accessToken: input.accessToken,
    });
  }
}
