package drive

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"reflect"
	"testing"

	driveapi "google.golang.org/api/drive/v3"
	"google.golang.org/api/option"
)

func TestSnippitAccountIdentity(t *testing.T) {
	for _, tt := range []struct {
		name string
		body string
		want map[string]string
	}{
		{"account", `{"user":{"permissionId":"fixture-drive","emailAddress":"private@example.test"}}`,
			map[string]string{"provider": "drive", "account_id": "fixture-drive"}},
		{"missing ID", `{"user":{"emailAddress":"private@example.test"}}`, nil},
	} {
		t.Run(tt.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet || r.URL.Path != "/drive/v3/about" ||
					r.URL.Query().Get("fields") != "user(permissionId)" {
					t.Errorf("unexpected Drive account request: %s %s", r.Method, r.URL)
				}
				w.Header().Set("Content-Type", "application/json")
				_, _ = io.WriteString(w, tt.body)
			}))
			defer server.Close()
			ctx := context.Background()
			service, err := driveapi.NewService(ctx, option.WithEndpoint(server.URL+"/drive/v3/"),
				option.WithHTTPClient(server.Client()))
			if err != nil {
				t.Fatal(err)
			}
			got, err := (&Fs{svc: service}).UserInfo(ctx)
			if (err != nil) != (tt.want == nil) || !reflect.DeepEqual(got, tt.want) {
				t.Fatalf("unexpected identity result: %v, %v", got, err)
			}
		})
	}
}
